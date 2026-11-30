//! Cost of `MapSource::Device` on `PtracePlatform` and `SeccompTrapPlatform`
//! (x86-64 and arm64), and of the two ways a device descriptor can reach the
//! process that maps it.
//!
//! One optimized invocation on one host measures:
//! 1. `Platform::map` + `Platform::unmap` of a registered device descriptor
//!    against an extent run of the same size (both untouched shared `memfd`s),
//!    on each backend. On systrap the extent's descriptor is cached in the stub
//!    after its first map; the device's is passed with every map.
//! 2. `BackingRegistry::register_device` / `unregister_device` on `/dev/zero`.
//! 3. A model of the descriptor hand-off, in a helper process that serves
//!    `mmap` / `munmap` requests over a `SOCK_SEQPACKET` pair as a stub does:
//!    the descriptor passed with every map request (`SCM_RIGHTS`, closed after
//!    `mmap`: what the `ptrace` and systrap stubs do) against the descriptor
//!    installed once and held by the mapping process.
//!
//! Alternatives alternate inside one loop, and which goes first flips every
//! iteration.
//!
//! Run in an optimized build with:
//! `cargo bench -p rvisor-kernel-platform --bench device_map`

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    eprintln!("device_map benchmark requires Linux x86_64 or aarch64");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn main() {
    if std::env::var_os(bench::MODEL_STUB_ENV).is_some() {
        bench::model_stub();
    }
    bench::run();
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod bench {
    use core::arch::asm;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::{
        CacheMode, DeviceRange, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError,
        Prot,
    };
    use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform, SeccompTrapPlatform};

    pub const MODEL_STUB_ENV: &str = "RVISOR_DEVICE_MAP_MODEL_STUB";

    const WARMUP: usize = 200;
    const ITERS: usize = 2_000;
    const REGISTER_BATCH: usize = 256;
    const REGISTER_BATCHES: usize = 40;

    /// Guest address of every mapping, and the device file offset.
    const ADDR: u64 = 0x1000_0000;
    const SIZES: [(&str, u64); 3] = [
        ("4 KiB", 4 << 10),
        ("2 MiB", 2 << 20),
        ("256 MiB", 256 << 20),
    ];
    const RW: Prot = Prot::READ.union(Prot::WRITE);

    #[cfg(target_arch = "x86_64")]
    mod nr {
        pub const CLOSE: usize = 3;
        pub const MMAP: usize = 9;
        pub const MUNMAP: usize = 11;
        pub const SENDMSG: usize = 46;
        pub const RECVMSG: usize = 47;
        pub const SOCKETPAIR: usize = 53;
        pub const MEMFD_CREATE: usize = 319;
    }
    #[cfg(target_arch = "aarch64")]
    mod nr {
        pub const CLOSE: usize = 57;
        pub const MMAP: usize = 222;
        pub const MUNMAP: usize = 215;
        pub const SENDMSG: usize = 211;
        pub const RECVMSG: usize = 212;
        pub const SOCKETPAIR: usize = 199;
        pub const MEMFD_CREATE: usize = 279;
    }
    use nr::{
        CLOSE as SYS_CLOSE, MEMFD_CREATE as SYS_MEMFD_CREATE, MMAP as SYS_MMAP,
        MUNMAP as SYS_MUNMAP, RECVMSG as SYS_RECVMSG, SENDMSG as SYS_SENDMSG,
        SOCKETPAIR as SYS_SOCKETPAIR,
    };

    const OP_MAP_PASSED: u64 = 1;
    const OP_MAP_HELD: u64 = 2;
    const OP_UNMAP: u64 = 3;
    const OP_INSTALL: u64 = 4;

    /// # Safety
    ///
    /// The arguments must be valid for system call `nr`.
    #[cfg(target_arch = "x86_64")]
    unsafe fn syscall(nr: usize, a: [usize; 6]) -> isize {
        let ret: isize;
        // SAFETY: the caller upholds the system call's own requirements.
        unsafe {
            asm!(
                "syscall",
                inlateout("rax") nr as isize => ret,
                in("rdi") a[0],
                in("rsi") a[1],
                in("rdx") a[2],
                in("r10") a[3],
                in("r8") a[4],
                in("r9") a[5],
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        ret
    }

    /// # Safety
    ///
    /// The arguments must be valid for system call `nr`.
    #[cfg(target_arch = "aarch64")]
    unsafe fn syscall(nr: usize, a: [usize; 6]) -> isize {
        let ret: isize;
        // SAFETY: the caller upholds the system call's own requirements.
        unsafe {
            asm!(
                "svc 0",
                in("x8") nr,
                inlateout("x0") a[0] as isize => ret,
                in("x1") a[1],
                in("x2") a[2],
                in("x3") a[3],
                in("x4") a[4],
                in("x5") a[5],
                options(nostack),
            );
        }
        ret
    }

    fn owned(fd: isize, what: &str) -> OwnedFd {
        assert!(fd >= 0, "{what} failed: {fd}");
        // SAFETY: the kernel just returned this descriptor and nothing else owns it.
        unsafe { OwnedFd::from_raw_fd(fd as RawFd) }
    }

    fn memfd(len: u64) -> File {
        let name = c"rvisor-device-map-bench";
        // SAFETY: `name` is NUL-terminated and outlives the call.
        let fd = unsafe { syscall(SYS_MEMFD_CREATE, [name.as_ptr() as usize, 1, 0, 0, 0, 0]) };
        let file = File::from(owned(fd, "memfd_create"));
        file.set_len(len).expect("size memfd");
        file
    }

    #[repr(C)]
    struct IoVec {
        base: *mut u8,
        len: usize,
    }

    #[repr(C)]
    struct MsgHdr {
        name: *mut u8,
        namelen: u32,
        iov: *mut IoVec,
        iovlen: usize,
        control: *mut CmsgFd,
        controllen: usize,
        flags: i32,
    }

    /// `cmsghdr` carrying one `SCM_RIGHTS` descriptor.
    #[repr(C)]
    struct CmsgFd {
        len: usize,
        level: i32,
        ty: i32,
        fd: i32,
        _pad: i32,
    }

    const CMSG_LEN_FD: usize = 20;

    fn send(sock: RawFd, words: [u64; 4], fd: Option<RawFd>) {
        let mut iov = IoVec {
            base: words.as_ptr() as *mut u8,
            len: 32,
        };
        let mut cmsg = CmsgFd {
            len: CMSG_LEN_FD,
            level: 1,
            ty: 1,
            fd: fd.unwrap_or(-1),
            _pad: 0,
        };
        let msg = MsgHdr {
            name: core::ptr::null_mut(),
            namelen: 0,
            iov: &raw mut iov,
            iovlen: 1,
            control: if fd.is_some() {
                &raw mut cmsg
            } else {
                core::ptr::null_mut()
            },
            controllen: if fd.is_some() { size_of::<CmsgFd>() } else { 0 },
            flags: 0,
        };
        // SAFETY: `msg`, and the `iov`, `words` and `cmsg` it points to, live across the call.
        let sent = unsafe {
            syscall(
                SYS_SENDMSG,
                [sock as usize, &raw const msg as usize, 0, 0, 0, 0],
            )
        };
        assert_eq!(sent, 32, "sendmsg");
    }

    /// Receive one message and the descriptor attached to it, if any.
    fn recv(sock: RawFd) -> Option<([u64; 4], Option<RawFd>)> {
        let mut words = [0u64; 4];
        let mut iov = IoVec {
            base: words.as_mut_ptr().cast(),
            len: 32,
        };
        let mut cmsg = CmsgFd {
            len: 0,
            level: 0,
            ty: 0,
            fd: -1,
            _pad: 0,
        };
        let mut msg = MsgHdr {
            name: core::ptr::null_mut(),
            namelen: 0,
            iov: &raw mut iov,
            iovlen: 1,
            control: &raw mut cmsg,
            controllen: size_of::<CmsgFd>(),
            flags: 0,
        };
        // MSG_CMSG_CLOEXEC, as the stub passes.
        // SAFETY: `msg` points to writable `iov`, `words` and `cmsg` that live across the call.
        let got = unsafe {
            syscall(
                SYS_RECVMSG,
                [sock as usize, &raw mut msg as usize, 0x4000_0000, 0, 0, 0],
            )
        };
        if got <= 0 {
            return None;
        }
        assert_eq!(got, 32, "recvmsg");
        let fd = (cmsg.len == CMSG_LEN_FD && cmsg.level == 1 && cmsg.ty == 1).then_some(cmsg.fd);
        Some((words, fd))
    }

    /// The helper process: fd 0 is its request socket, as in a stub.
    pub fn model_stub() -> ! {
        // The helper is only ever asked to map and unmap at `ADDR`, which nothing
        // else in it uses, and to close descriptors it was sent.
        let mmap = |addr: u64, len: u64, fd: RawFd, offset: u64| {
            let args = [
                addr as usize,
                len as usize,
                0x3,  // PROT_READ | PROT_WRITE
                0x11, // MAP_SHARED | MAP_FIXED
                fd as usize,
                offset as usize,
            ];
            // SAFETY: see above; the range holds no Rust object.
            unsafe { syscall(SYS_MMAP, args) }
        };
        let munmap = |addr: u64, len: u64| {
            // SAFETY: see above.
            unsafe { syscall(SYS_MUNMAP, [addr as usize, len as usize, 0, 0, 0, 0]) }
        };
        let close = |fd: RawFd| {
            // SAFETY: `fd` came over the socket and nothing else owns it.
            unsafe { syscall(SYS_CLOSE, [fd as usize, 0, 0, 0, 0, 0]) }
        };
        let mut held: RawFd = -1;
        while let Some(([op, addr, len, offset], fd)) = recv(0) {
            let ret = match (op, fd) {
                (OP_MAP_PASSED, Some(fd)) => {
                    let ret = mmap(addr, len, fd, offset);
                    close(fd);
                    ret
                }
                (OP_MAP_HELD, None) => mmap(addr, len, held, offset),
                (OP_UNMAP, None) => munmap(addr, len),
                (OP_INSTALL, Some(fd)) => {
                    if held >= 0 {
                        close(held);
                    }
                    held = fd;
                    0
                }
                _ => -22,
            };
            send(0, [ret as u64, 0, 0, 0], None);
        }
        std::process::exit(0);
    }

    /// Kills and reaps the helper process on drop.
    struct ModelStub {
        child: Child,
        sock: OwnedFd,
    }

    impl ModelStub {
        fn spawn() -> Self {
            let mut fds = [-1i32; 2];
            // AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC.
            // SAFETY: `fds` is a writable array of two descriptors.
            let rc = unsafe {
                syscall(
                    SYS_SOCKETPAIR,
                    [1, 5 | 0x8_0000, 0, fds.as_mut_ptr() as usize, 0, 0],
                )
            };
            assert_eq!(rc, 0, "socketpair");
            let sock = owned(fds[0] as isize, "socketpair");
            let theirs = owned(fds[1] as isize, "socketpair");
            let child = Command::new(std::env::current_exe().expect("current_exe"))
                .env(MODEL_STUB_ENV, "1")
                .stdin(Stdio::from(theirs))
                .spawn()
                .expect("spawn model stub");
            Self { child, sock }
        }

        fn call(&self, op: u64, len: u64, fd: Option<RawFd>) -> u64 {
            send(self.sock.as_raw_fd(), [op, ADDR, len, ADDR], fd);
            recv(self.sock.as_raw_fd()).expect("model stub reply").0[0]
        }
    }

    impl Drop for ModelStub {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[derive(Default)]
    struct Samples(Vec<Duration>);

    impl Samples {
        fn time<T>(&mut self, f: impl FnOnce() -> T) -> T {
            let start = Instant::now();
            let out = f();
            self.0.push(start.elapsed());
            out
        }

        /// p50 and p99 in microseconds, after dropping the warm-up samples.
        fn p50_p99(&mut self) -> (f64, f64) {
            let measured = &mut self.0[WARMUP..];
            measured.sort_unstable();
            let at = |q: usize| measured[(measured.len() - 1) * q / 100].as_secs_f64() * 1e6;
            (at(50), at(99))
        }
    }

    fn row(size: &str, what: &str, map: &mut Samples, unmap: &mut Samples) {
        let (map_p50, map_p99) = map.p50_p99();
        let (unmap_p50, unmap_p99) = unmap.p50_p99();
        println!(
            "{size:<8} | {what:<30} | {map_p50:>10.2} | {map_p99:>10.2} | {unmap_p50:>12.2} | {unmap_p99:>12.2}"
        );
    }

    fn header(title: &str) {
        println!();
        println!("=== {title} (warmup={WARMUP}, n={ITERS}) ===");
        println!(
            "{:<8} | {:<30} | {:>10} | {:>10} | {:>12} | {:>12}",
            "size", "source", "map p50 us", "map p99 us", "unmap p50 us", "unmap p99 us"
        );
    }

    fn bench_platform<P: Platform>(
        name: &str,
        new: impl FnOnce(Arc<BackingRegistry>) -> Result<P, PlatformError>,
    ) {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = new(Arc::clone(&registry)).expect(name);
        let space = plat.new_address_space().expect("new_address_space");

        header(&format!("{name} map + unmap, untouched shared memfd"));
        for (name, len) in SIZES {
            let at = GuestRange::new(ADDR, len);
            let region = host.alloc_backing(len as usize).expect("alloc_backing");
            let extents = MapSource::Extents(ExtentRun {
                region: region.id,
                offset: 0,
                len,
            });
            let device_id = registry.register_device_for_test(memfd(ADDR + len).into());
            let device = MapSource::Device(DeviceRange {
                device_id,
                offset: ADDR,
                len,
                cache_mode: CacheMode::Uncached,
            });

            let mut samples: [Samples; 4] = Default::default();
            for iter in 0..WARMUP + ITERS {
                let mut order = [(0, extents), (1, device)];
                if iter % 2 == 1 {
                    order.reverse();
                }
                for (i, src) in order {
                    samples[2 * i]
                        .time(|| plat.map(space, at, src, RW))
                        .expect("map");
                    samples[2 * i + 1]
                        .time(|| plat.unmap(space, at))
                        .expect("unmap");
                }
            }
            let [extent_map, extent_unmap, device_map, device_unmap] = &mut samples;
            row(name, "extents", extent_map, extent_unmap);
            row(name, "device", device_map, device_unmap);

            assert!(registry.unregister_device(device_id));
            host.release_region(region.id).expect("release_region");
        }
        plat.destroy_address_space(space)
            .expect("destroy_address_space");
    }

    fn bench_registry() {
        let registry = BackingRegistry::new();
        let dev = File::open("/dev/zero").expect("open /dev/zero");
        let mut register = Duration::ZERO;
        let mut unregister = Duration::ZERO;
        for _ in 0..REGISTER_BATCHES {
            let fds: Vec<OwnedFd> = (0..REGISTER_BATCH)
                .map(|_| dev.try_clone().expect("dup").into())
                .collect();
            let start = Instant::now();
            let ids: Vec<u32> = fds
                .into_iter()
                .map(|fd| registry.register_device(fd).expect("register_device"))
                .collect();
            register += start.elapsed();
            let start = Instant::now();
            for id in ids {
                assert!(registry.unregister_device(id));
            }
            unregister += start.elapsed();
        }
        let n = (REGISTER_BATCH * REGISTER_BATCHES) as f64;
        println!();
        println!("=== BackingRegistry device registration (n={n}) ===");
        println!(
            "register_device: {:.1} ns/op | unregister_device (closes the descriptor): {:.1} ns/op",
            register.as_secs_f64() * 1e9 / n,
            unregister.as_secs_f64() * 1e9 / n,
        );
    }

    fn bench_model() {
        let stub = ModelStub::spawn();
        header("Descriptor hand-off model: one seqpacket round trip to a helper process");
        let mut install = Samples::default();
        for (name, len) in SIZES {
            let dev = memfd(ADDR + len);
            let fd = dev.as_raw_fd();
            let mut samples: [Samples; 4] = Default::default();
            for iter in 0..WARMUP + ITERS {
                assert_eq!(install.time(|| stub.call(OP_INSTALL, 0, Some(fd))), 0);
                let mut order = [(0, OP_MAP_PASSED, Some(fd)), (1, OP_MAP_HELD, None)];
                if iter % 2 == 1 {
                    order.reverse();
                }
                for (i, op, fd) in order {
                    assert_eq!(samples[2 * i].time(|| stub.call(op, len, fd)), ADDR);
                    assert_eq!(
                        samples[2 * i + 1].time(|| stub.call(OP_UNMAP, len, None)),
                        0
                    );
                }
            }
            let [passed_map, passed_unmap, held_map, held_unmap] = &mut samples;
            row(name, "passed with each map", passed_map, passed_unmap);
            row(name, "held by the mapping process", held_map, held_unmap);
        }
        let (p50, p99) = install.p50_p99();
        println!(
            "install one held descriptor in one process (replacing the last): p50 {p50:.2} us | p99 {p99:.2} us"
        );
    }

    pub fn run() {
        bench_platform("PtracePlatform", PtracePlatform::with_registry);
        bench_platform("SeccompTrapPlatform", SeccompTrapPlatform::with_registry);
        bench_registry();
        bench_model();
    }
}
