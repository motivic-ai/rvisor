use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;

const NV_IOCTL_MAGIC: u32 = 70; // b'F'
const NV_ESC_RM_CONTROL: u32 = 0x2a;
const NV_ESC_RM_ALLOC: u32 = 0x2b;
const NV_ESC_REGISTER_FD: u32 = 0xc9;
const NV_ESC_CHECK_VERSION_STR: u32 = 0xd2;
const NV_ESC_IOCTL_XFER_CMD: u32 = 0xd3;

const NV0000_CTRL_CMD_SYSTEM_GET_FEATURES: u32 = 0x1f0;
const NV01_ROOT_CLIENT: u32 = 0x0000_0041;
const NV01_DEVICE_0: u32 = 0x0000_0080;
/// `sizeof(NV0080_ALLOC_PARAMETERS)` across R550–R620.
const NV0080_ALLOC_PARAMETERS_SIZE: usize = 56;

const NVOS21_SIZE: usize = 32;
const NVOS54_SIZE: usize = 32;
const NVOS64_SIZE: usize = 48;
const NV_IOCTL_XFER_SIZE: usize = 16;
const NV_IOCTL_REGISTER_FD_SIZE: usize = 4;

const CLIENT: u32 = 0xc1d0_0001;
const UVM_INITIALIZE: u64 = 0x3000_0001;
/// A class no driver knows: the proxy must deny it whatever handlers exist.
pub const UNKNOWN_CLASS: u32 = 0x00de_ad00;

extern "C" fn close_and_exit(fd: *mut libc::c_void) -> libc::c_int {
    // SAFETY: a clone child on its own stack; close and _exit touch nothing of the parent's.
    unsafe {
        libc::close(fd as usize as i32);
        libc::_exit(0)
    }
}

fn iowr(nr: u32, size: usize) -> u64 {
    (3 << 30) | ((size as u64) << 16) | (u64::from(NV_IOCTL_MAGIC) << 8) | u64::from(nr)
}

fn ioctl(file: &File, request: u64, block: &mut [u8]) {
    // SAFETY: `block` is a live buffer at least as long as the request's `_IOC_SIZE`.
    unsafe { libc::ioctl(file.as_raw_fd(), request as libc::Ioctl, block.as_mut_ptr()) };
}

fn encode_nvos21(h_object_new: u32, h_class: u32) -> [u8; NVOS21_SIZE] {
    let mut b = [0u8; NVOS21_SIZE];
    b[8..12].copy_from_slice(&h_object_new.to_le_bytes());
    b[12..16].copy_from_slice(&h_class.to_le_bytes());
    b
}

fn encode_nvos64(
    h_root: u32,
    h_object_parent: u32,
    h_object_new: u32,
    h_class: u32,
    p_alloc_parms: u64,
    params_size: u32,
) -> [u8; NVOS64_SIZE] {
    let mut b = [0u8; NVOS64_SIZE];
    b[0..4].copy_from_slice(&h_root.to_le_bytes());
    b[4..8].copy_from_slice(&h_object_parent.to_le_bytes());
    b[8..12].copy_from_slice(&h_object_new.to_le_bytes());
    b[12..16].copy_from_slice(&h_class.to_le_bytes());
    b[16..24].copy_from_slice(&p_alloc_parms.to_le_bytes());
    b[32..36].copy_from_slice(&params_size.to_le_bytes());
    b
}

fn encode_xfer(cmd: u32, size: u32, ptr: u64) -> [u8; NV_IOCTL_XFER_SIZE] {
    let mut b = [0u8; NV_IOCTL_XFER_SIZE];
    b[0..4].copy_from_slice(&cmd.to_le_bytes());
    b[4..8].copy_from_slice(&size.to_le_bytes());
    b[8..16].copy_from_slice(&ptr.to_le_bytes());
    b
}

fn alloc64(file: &File, parent: u32, new: u32, class: u32, params: &mut [u8]) {
    let mut p = encode_nvos64(
        CLIENT,
        parent,
        new,
        class,
        params.as_mut_ptr() as u64,
        params.len() as u32,
    );
    ioctl(file, iowr(NV_ESC_RM_ALLOC, NVOS64_SIZE), &mut p);
}

fn control(cmd: u32, params: &mut [u8]) -> [u8; NVOS54_SIZE] {
    let mut b = [0u8; NVOS54_SIZE];
    b[0..4].copy_from_slice(&CLIENT.to_le_bytes());
    b[4..8].copy_from_slice(&CLIENT.to_le_bytes());
    b[8..12].copy_from_slice(&cmd.to_le_bytes());
    b[16..24].copy_from_slice(&(params.as_mut_ptr() as u64).to_le_bytes());
    b[24..28].copy_from_slice(&(params.len() as u32).to_le_bytes());
    b
}

/// Times `n` control-shaped ioctls on `path`: what one call costs with and without the recorder.
fn bench(n: &str, path: &str) -> i32 {
    let (Ok(n), Ok(file)) = (n.parse::<u32>(), File::open(path)) else {
        eprintln!("nv_trace_selftest: --bench needs a count and a readable path");
        return 2;
    };
    let mut features = [0u8; 4];
    let request = iowr(NV_ESC_RM_CONTROL, NVOS54_SIZE);
    let mut block = control(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES, &mut features);
    let start = std::time::Instant::now();
    for _ in 0..n {
        ioctl(&file, request, &mut block);
    }
    let ns = start.elapsed().as_nanos() / u128::from(n.max(1));
    println!("nv_trace_selftest: bench n={n} ns_per_ioctl={ns}");
    0
}

pub fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, n, path] = &args[..]
        && flag == "--bench"
    {
        return bench(n, path);
    }
    let [ctl, gpu, uvm] = &args[..] else {
        eprintln!("usage: nv_trace_selftest CTL_PATH GPU_PATH UVM_PATH | --bench N PATH");
        return 2;
    };
    let open = |path: &String| OpenOptions::new().read(true).write(true).open(path);
    let (Ok(ctl), Ok(gpu), Ok(uvm)) = (open(ctl), open(gpu), open(uvm)) else {
        eprintln!("nv_trace_selftest: cannot open the stand-in devices");
        return 1;
    };

    let mut root = encode_nvos21(CLIENT, NV01_ROOT_CLIENT);
    ioctl(&ctl, iowr(NV_ESC_RM_ALLOC, NVOS21_SIZE), &mut root);
    alloc64(
        &ctl,
        CLIENT,
        0x5c00_0001,
        NV01_DEVICE_0,
        &mut [0u8; NV0080_ALLOC_PARAMETERS_SIZE],
    );
    alloc64(&ctl, CLIENT, 0x5c00_0002, UNKNOWN_CLASS, &mut [0u8; 24]);

    let mut features = [0u8; 4];
    let request = iowr(NV_ESC_RM_CONTROL, NVOS54_SIZE);
    let mut block = control(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES, &mut features);
    ioctl(&ctl, request, &mut block);
    let mut xfer = encode_xfer(
        NV_ESC_RM_CONTROL,
        block.len() as u32,
        block.as_mut_ptr() as u64,
    );
    ioctl(
        &ctl,
        iowr(NV_ESC_IOCTL_XFER_CMD, NV_IOCTL_XFER_SIZE),
        &mut xfer,
    );

    let mut register = ctl.as_raw_fd().to_le_bytes();
    ioctl(
        &gpu,
        iowr(NV_ESC_REGISTER_FD, NV_IOCTL_REGISTER_FD_SIZE),
        &mut register,
    );

    let mut init = [0u8; 16];
    ioctl(&uvm, UVM_INITIALIZE, &mut init);
    // SAFETY: plain syscalls on descriptors and buffers owned by this function; the
    // mapping is released before returning.
    unsafe {
        libc::syscall(
            libc::SYS_ioctl,
            uvm.as_raw_fd(),
            UVM_INITIALIZE,
            init.as_mut_ptr(),
        );
        let len = 2 * 4096;
        let map = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            uvm.as_raw_fd(),
            0,
        );
        if map != libc::MAP_FAILED {
            libc::munmap(map, len);
        }
        let mut pfd = libc::pollfd {
            fd: ctl.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        libc::poll(&mut pfd, 1, 0);
        let dup = libc::dup(gpu.as_raw_fd());
        libc::ioctl(
            dup,
            iowr(NV_ESC_CHECK_VERSION_STR, 0) as libc::Ioctl,
            0usize,
        );
        libc::close(dup);

        // Bad pointers that the kernel answers with EFAULT: the recorder must not fault (glibc's
        // ppoll reads its timeout itself, so a bad one faults natively and is not tried).
        libc::poll(std::ptr::dangling_mut(), 1, 0);
        let ep = libc::epoll_create1(libc::EPOLL_CLOEXEC);
        libc::epoll_ctl(
            ep,
            libc::EPOLL_CTL_ADD,
            ctl.as_raw_fd(),
            std::ptr::dangling_mut(),
        );
        libc::close(ep);

        // A vfork-style child (CLONE_VM | CLONE_VFORK, as posix_spawn makes) shares our
        // memory: its close of a recorded descriptor must leave the recorder's state alone,
        // so the next ioctl is on a known descriptor. It runs on its own stack.
        let mut stack = vec![0u128; 4096];
        let top = stack.as_mut_ptr().add(stack.len()).cast();
        let flags = libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD;
        let arg = ctl.as_raw_fd() as usize as *mut libc::c_void;
        let pid = libc::clone(close_and_exit, top, flags, arg);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
        libc::ioctl(ctl.as_raw_fd(), request as libc::Ioctl, block.as_mut_ptr());
    }
    println!("nv_trace_selftest: done");
    0
}
