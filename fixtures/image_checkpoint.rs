//! Check an image-backed open file, mutable shared mapping, private CoW and an unfaulted page
//! after a live checkpoint resumes in a fresh warden.
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::time::Duration;

unsafe extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
}

fn main() {
    fs::remove_file("/etc/doomed").unwrap();
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open("/data/state")
        .unwrap();
    file.write_all(&vec![0x28; 3 * 4096 - 15]).unwrap();
    file.seek(SeekFrom::Start(1)).unwrap();
    let mut alias = file.try_clone().unwrap();
    let shared = unsafe { mmap(std::ptr::null_mut(), 12288, 3, 1, file.as_raw_fd(), 0) };
    let private = unsafe { mmap(std::ptr::null_mut(), 12288, 3, 2, file.as_raw_fd(), 0) };
    assert_ne!(shared as isize, -1);
    assert_ne!(private as isize, -1);
    unsafe {
        shared.write_volatile(0x45);
        private.add(4096).write_volatile(0x67);
        assert_eq!(private.read_volatile(), 0x45);
        if std::env::args().nth(1).as_deref() == Some("dirty-tail") {
            shared.add(12287).write_volatile(0xa6);
        }
    }
    let state = std::hint::black_box(vec![0x98; 51_137]);
    println!("READY");
    loop {
        if fs::read_to_string("/run/rvisor/events")
            .unwrap()
            .contains("resumed 1")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(state.iter().all(|v| *v == 0x98));
    assert_eq!(file.stream_position().unwrap(), 1);
    let mut buf = [0; 3];
    alias.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, &[0x28; 3]);
    assert_eq!(file.stream_position().unwrap(), 4);
    assert_eq!(fs::read("/data/state").unwrap()[0], 0x45);
    let reopened = OpenOptions::new().write(true).open("/data/state").unwrap();
    reopened.write_at(&[0x5a], 0).unwrap();
    unsafe {
        assert_eq!(shared.read_volatile(), 0x5a);
        assert_eq!(private.read_volatile(), 0x5a);
        assert_eq!(private.add(4096).read_volatile(), 0x67);
        assert_eq!(private.add(8192).read_volatile(), 0x28);
        assert_eq!(private.add(12287).read_volatile(), 0);
    }
    println!("PASS");
}
