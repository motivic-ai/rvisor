use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;

use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    NvIoctlRegisterFd, NvIoctlXfer, Nvos21Parameters, Nvos54Parameters, Nvos64Parameters,
};
use rvisor_warden_gpu::abi::{DriverAbi, NvHandle, NvP64};

const CLIENT: NvHandle = NvHandle(0xc1d0_0001);
const UVM_INITIALIZE: u64 = c::UVM_INITIALIZE as u64;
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
    (3 << 30) | ((size as u64) << 16) | (u64::from(c::NV_IOCTL_MAGIC) << 8) | u64::from(nr)
}

fn ioctl(file: &File, request: u64, block: &mut [u8]) {
    // SAFETY: `block` is a live buffer at least as long as the request's `_IOC_SIZE`.
    unsafe { libc::ioctl(file.as_raw_fd(), request as libc::Ioctl, block.as_mut_ptr()) };
}

fn alloc64(file: &File, parent: NvHandle, new: u32, class: u32, params: &mut [u8]) {
    let p = Nvos64Parameters {
        h_root: CLIENT,
        h_object_parent: parent,
        h_object_new: NvHandle(new),
        h_class: class,
        p_alloc_parms: NvP64(params.as_mut_ptr() as u64),
        params_size: params.len() as u32,
        ..Default::default()
    };
    ioctl(
        file,
        iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
        &mut p.to_bytes(),
    );
}

fn control(cmd: u32, params: &mut [u8]) -> Vec<u8> {
    Nvos54Parameters {
        h_client: CLIENT,
        h_object: CLIENT,
        cmd,
        params: NvP64(params.as_mut_ptr() as u64),
        params_size: params.len() as u32,
        ..Default::default()
    }
    .to_bytes()
}

/// Times `n` control-shaped ioctls on `path`: what one call costs with and without the recorder.
fn bench(n: &str, path: &str) -> i32 {
    let (Ok(n), Ok(file)) = (n.parse::<u32>(), File::open(path)) else {
        eprintln!("nv_trace_selftest: --bench needs a count and a readable path");
        return 2;
    };
    let mut features = [0u8; 4];
    let request = iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE);
    let mut block = control(c::NV0000_CTRL_CMD_SYSTEM_GET_FEATURES, &mut features);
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
    let abi = DriverAbi::for_version(DriverAbi::supported_versions()[0], true).expect("abi");
    let device_params = abi.rm_alloc(c::NV01_DEVICE_0).map_or(0, |s| s.max_payload);

    let root = Nvos21Parameters {
        h_object_new: CLIENT,
        h_class: c::NV01_ROOT_CLIENT.raw(),
        ..Default::default()
    };
    ioctl(
        &ctl,
        iowr(c::NV_ESC_RM_ALLOC, Nvos21Parameters::SIZE),
        &mut root.to_bytes(),
    );
    alloc64(
        &ctl,
        CLIENT,
        0x5c00_0001,
        c::NV01_DEVICE_0.raw(),
        &mut vec![0u8; device_params as usize],
    );
    alloc64(&ctl, CLIENT, 0x5c00_0002, UNKNOWN_CLASS, &mut [0u8; 24]);

    let mut features = [0u8; 4];
    let request = iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE);
    let mut block = control(c::NV0000_CTRL_CMD_SYSTEM_GET_FEATURES, &mut features);
    ioctl(&ctl, request, &mut block);
    let xfer = NvIoctlXfer {
        cmd: c::NV_ESC_RM_CONTROL,
        size: block.len() as u32,
        ptr: NvP64(block.as_mut_ptr() as u64),
    };
    ioctl(
        &ctl,
        iowr(c::NV_ESC_IOCTL_XFER_CMD, NvIoctlXfer::SIZE),
        &mut xfer.to_bytes(),
    );

    let register = NvIoctlRegisterFd {
        ctl_fd: ctl.as_raw_fd(),
    };
    ioctl(
        &gpu,
        iowr(c::NV_ESC_REGISTER_FD, NvIoctlRegisterFd::SIZE),
        &mut register.to_bytes(),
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
            iowr(c::NV_ESC_CHECK_VERSION_STR, 0) as libc::Ioctl,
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
