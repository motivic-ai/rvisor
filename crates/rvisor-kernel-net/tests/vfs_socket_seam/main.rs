#![forbid(unsafe_code)]

//! End-to-end integration tests for the `rvisor-kernel-net` <-> `rvisor-kernel-fs`
//! VFS socket seam (Issue #13 Part 1):
//! 1. Full `AF_INET` & `AF_INET6` TCP client/server + dual-stack through `Vfs` + `FdTable`
//! 2. `AF_INET` & `AF_INET6` UDP + ICMP ping sockets through `Vfs` + `FdTable`
//! 3. `AF_UNIX` `socketpair`, named/abstract `bind`/`connect`/`accept4`, `SCM_RIGHTS` FD
//!    passing with `FileDescriptionTable::pin_counts` external/inflight accounting, and
//!    `SCM_CREDENTIALS`
//! 4. `AF_NETLINK` (`NETLINK_ROUTE`) `RTM_GETLINK` / `RTM_GETADDR` / `RTM_GETROUTE` and
//!    `SIOCGIF*` interface ioctls
//! 5. `ReadinessListener` wakeup delivery on RX, peer close, `tx_waker` + NIC RX/TX, and
//!    `NetSubsystem::on_clone` (proving callbacks fire strictly outside all locks)
//! 6. `/proc/net/*` and `/proc/sys/net/*` read & write through real `vfs.open`/`read`/`write`
//! 7. `sockabi` binary wire codecs, truncation semantics, and `cmsghdr` alignment

use core::sync::atomic::{AtomicUsize, Ordering};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{
    EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLLERR, EPOLLET, EPOLLHUP, EPOLLIN, EPOLLRDHUP,
    EpollEvent, EpollWaitOutcome, FD_CLOEXEC, FdTable, MemFs, MountFlags, OpenFlags, PollEvents,
    ReadinessListener, S_IFMT, S_IFSOCK, SeekFrom, Vfs,
};
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, AF_NETLINK, AF_UNIX, Errno, IPPROTO_TCP, IPPROTO_UDP, MsgFlags,
    PeerCredentials, SCM_MAX_FD, SOCK_DGRAM, SOCK_SEQPACKET, SOCK_STREAM, SOL_SOCKET, ShutdownHow,
};
use rvisor_kernel_net::addr::JobId;
use rvisor_kernel_net::icmp::IPPROTO_ICMP;
use rvisor_kernel_net::iface::{ETH0_IFINDEX, IFF_LOOPBACK, IFF_UP, LO_IFINDEX};
use rvisor_kernel_net::netlink::wire::{
    NETLINK_ROUTE, NLM_F_DUMP, NLM_F_REQUEST, NLMSG_DONE, NlMsgHeader, RTM_GETADDR, RTM_GETLINK,
    RTM_GETROUTE, RTM_NEWADDR, RTM_NEWLINK, RTM_NEWROUTE, parse_netlink_messages,
};
use rvisor_kernel_net::sockabi::{
    CMSG_HDR_LEN, FIONBIO, FIONREAD, IFREQ_LEN, LinuxCmsg, LinuxIovec, LinuxMsgHdr, LinuxSockAddr,
    SIOCGIFADDR, SIOCGIFFLAGS, SIOCGIFHWADDR, SIOCGIFINDEX, SIOCGIFMTU, SIOCGIFNETMASK,
    SOCK_CLOEXEC, SOCK_NONBLOCK, cmsg_align, cmsg_space, decode_accept4_flags, decode_cmsgs,
    decode_sock_type, decode_sockaddr, encode_cmsgs, encode_sockaddr, max_rights_for_cmsg_buf,
};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::unix::types::UnixAddr;
use rvisor_kernel_net::vfs_seam::{NetSubsystem, SendMsgControl};
use rvisor_kernel_net::wire::icmp::ICMPV4_ECHO_REQUEST;
use rvisor_kernel_net::wire::nic::VecTxSink;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};
use rvisor_kernel_task::{ClockId, Deadline, TaskHandleSet};

#[path = "../common/mod.rs"]
mod common;
use common::ensure_test_host;

mod epoll;
mod inet;
mod inet_udp;
mod netlink_proc;
mod unix;
mod unix_snapshot;
mod unix_snapshot_validation;

struct TestSandbox {
    _domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    thread: RegisteredThread,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    net: Arc<NetSubsystem>,
}

impl TestSandbox {
    fn new(seq: u64) -> Self {
        ensure_test_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        let net = NetSubsystem::new_default(JobId::new(1, seq));
        net.register_with_vfs(&vfs);
        Self {
            _domain: domain,
            vfs,
            _root_mem: root_mem,
            thread,
            fs_ctx,
            fds,
            net,
        }
    }
}

fn read_all_path(sb: &TestSandbox, path: &[u8]) -> String {
    let fd = sb
        .vfs
        .open(&sb.thread, sb.fs_ctx, &sb.fds, path, OpenFlags::RDONLY, 0)
        .unwrap();
    let mut out = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let n = sb.vfs.read(&sb.thread, &sb.fds, fd, &mut chunk).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
    }
    sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    String::from_utf8(out).unwrap()
}
