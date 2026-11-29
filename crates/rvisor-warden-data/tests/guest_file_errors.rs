#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{AttrContext, AttrOps, OpenFlags, PollEvents};
use rvisor_kernel_table::Handle;
use rvisor_warden_data::{DataFile, WriteMode};

const ECONNREFUSED: Errno = Errno(111);
const ECONNRESET: Errno = Errno(104);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-datafile-err-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ctx(open_id: u64, flags: OpenFlags) -> AttrContext {
    AttrContext {
        file: Handle::INVALID,
        inode: Handle::INVALID,
        ino: 0,
        open_id,
        offset: 0,
        flags,
        uid: 0,
        gid: 0,
    }
}

#[test]
fn open_fails_when_server_is_down() {
    let dir = TempDir::new();
    let file = DataFile::new(dir.0.join("absent.sock"), WriteMode::Forward);
    let err = file.on_open(&ctx(1, OpenFlags::RDWR)).unwrap_err();
    assert_eq!(err, Errno::ENOENT);
    assert_eq!(file.open_count(), 0);

    let path = dir.0.join("closed.sock");
    drop(UnixListener::bind(&path).unwrap());
    let file = DataFile::new(&path, WriteMode::Forward);
    let err = file.on_open(&ctx(2, OpenFlags::RDWR)).unwrap_err();
    assert_eq!(err, ECONNREFUSED);
    assert_eq!(file.open_count(), 0);
}

#[test]
fn server_closing_mid_reply_gives_partial_bytes_then_eof_then_epipe() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut req = [0u8; 24];
        s.read_exact(&mut req).unwrap();
        s.write_all(&req[..10]).unwrap();
        req
    });

    let file = DataFile::new(&path, WriteMode::Forward);
    let c = ctx(7, OpenFlags::RDWR);
    file.on_open(&c).unwrap();
    let req: Vec<u8> = (0..24).collect();
    assert_eq!(file.store(&c, &req).unwrap(), 24);
    assert_eq!(server.join().unwrap(), req.as_slice());

    let mut got = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        let n = file.show_chunk(&c, 0, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    assert_eq!(got, &req[..10]);
    assert!(file.poll_readiness(&c).contains(PollEvents::HUP));

    let mut err = Ok(0);
    for _ in 0..2 {
        err = file.store(&c, &req);
    }
    assert!(
        matches!(err, Err(Errno::EPIPE) | Err(ECONNRESET)),
        "{err:?}"
    );
    file.on_close(&c);
    assert_eq!(file.open_count(), 0);
}

#[test]
fn nonblocking_read_is_eagain_until_reply_arrives() {
    let dir = TempDir::new();
    let path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let file = DataFile::new(&path, WriteMode::Coalesce);
    let c = ctx(3, OpenFlags::RDWR | OpenFlags::NONBLOCK);
    file.on_open(&c).unwrap();
    let (mut s, _) = listener.accept().unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

    let mut buf = [0u8; 16];
    assert_eq!(file.show_chunk(&c, 0, &mut buf), Err(Errno::EAGAIN));
    assert!(!file.poll_readiness(&c).contains(PollEvents::IN));

    assert_eq!(file.store(&c, b"ping").unwrap(), 4);
    let ev = file.poll_readiness(&c);
    assert!(ev.contains(PollEvents::OUT), "{ev:?}");
    let mut req = [0u8; 4];
    s.read_exact(&mut req).unwrap();
    assert_eq!(&req, b"ping");

    s.write_all(b"pong").unwrap();
    assert!(file.poll_readiness(&c).contains(PollEvents::IN));
    assert_eq!(file.show_chunk(&c, 0, &mut buf).unwrap(), 4);
    assert_eq!(&buf[..4], b"pong");
    file.on_close(&c);
}
