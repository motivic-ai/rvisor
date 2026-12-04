#![forbid(unsafe_code)]

//! Regression tests for Phase 3 Wave 8b (`NETLINK_ROUTE` user-to-user multicast/unicast
//! and ICMP ping socket `IP_PKTINFO` / `IPV6_RECVPKTINFO` ancillary data).

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, PollEvents, Vfs};
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, AF_NETLINK, AF_UNSPEC, IPPROTO_IP, IPPROTO_IPV6, MsgFlags, SOCK_DGRAM,
    SOCK_RAW, net_errno,
};
use rvisor_kernel_net::addr::JobId;
use rvisor_kernel_net::icmp::{IPPROTO_ICMP, IPPROTO_ICMPV6};
use rvisor_kernel_net::netlink::wire::{
    NETLINK_ROUTE, NLM_F_DUMP, NLM_F_REQUEST, NetlinkMsgBuilder, RTM_GETADDR, RTM_GETLINK,
    RTM_GETROUTE, RTM_NEWADDR, RTM_NEWLINK, RTM_NEWROUTE, RTMGRP_IPV4_IFADDR,
    parse_netlink_messages,
};
use rvisor_kernel_net::sockabi::{LinuxCmsg, LinuxSockAddr};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

const SOL_NETLINK: i32 = 270;
const NETLINK_ADD_MEMBERSHIP: i32 = 1;
const RTNLGRP_IPV4_IFADDR: i32 = 5; // 1 << (5 - 1) == 0x10 == RTMGRP_IPV4_IFADDR

const IP_PKTINFO: i32 = 8;
const IPV6_RECVPKTINFO: i32 = 49;
const IPV6_PKTINFO: i32 = 50;

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct SafeTestHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl SafeTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }
}

impl Host for SafeTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (idx, b) in buf.iter_mut().enumerate() {
            *b = (idx as u8).wrapping_mul(17).wrapping_add(3);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_test_host() {
    static HOST: OnceLock<SafeTestHost> = OnceLock::new();
    let h = HOST.get_or_init(SafeTestHost::new);
    let _ = init_host(h);
}

struct TestSandbox {
    _domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    thread: RegisteredThread,
    fds: Arc<FdTable>,
    net: Arc<NetSubsystem>,
}

impl TestSandbox {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        ensure_test_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fds = FdTable::with_default_limit();
        let net = NetSubsystem::new_default(JobId::new(8, SEQ.fetch_add(1, Ordering::Relaxed)));
        net.register_with_vfs(&vfs);
        Self {
            _domain: domain,
            vfs,
            _root_mem: root_mem,
            thread,
            fds,
            net,
        }
    }

    fn netlink_socket(&self) -> u32 {
        self.net
            .socket(
                &self.vfs,
                &self.thread,
                &self.fds,
                i32::from(AF_NETLINK),
                SOCK_RAW,
                NETLINK_ROUTE,
            )
            .unwrap()
    }
}

#[test]
fn netlink_route_user_multicast_delivers_to_subscribers_only() {
    let sb = TestSandbox::new();

    // Receiver A subscribed via bind(groups).
    let rx_bind = sb.netlink_socket();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx_bind,
            &LinuxSockAddr::Netlink {
                pid: 0,
                groups: RTMGRP_IPV4_IFADDR,
            },
        )
        .unwrap();

    // Receiver B subscribed via setsockopt(SOL_NETLINK, NETLINK_ADD_MEMBERSHIP).
    let rx_opt = sb.netlink_socket();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx_opt,
            &LinuxSockAddr::Netlink { pid: 0, groups: 0 },
        )
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx_opt,
            SOL_NETLINK,
            NETLINK_ADD_MEMBERSHIP,
            &RTNLGRP_IPV4_IFADDR.to_ne_bytes(),
        )
        .unwrap();

    // Receiver C is bound but unsubscribed.
    let rx_unsub = sb.netlink_socket();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx_unsub,
            &LinuxSockAddr::Netlink { pid: 0, groups: 0 },
        )
        .unwrap();

    // Sender starts unbound; sendto must auto-bind it.
    let sender = sb.netlink_socket();
    let payload = b"wave8b-netlink-multicast-payload";
    let dst = LinuxSockAddr::Netlink {
        pid: 0,
        groups: RTMGRP_IPV4_IFADDR,
    };
    let n = sb
        .net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sender,
            payload,
            MsgFlags::EMPTY,
            Some(&dst),
        )
        .unwrap();
    assert_eq!(n, payload.len());

    let LinuxSockAddr::Netlink {
        pid: sender_pid, ..
    } = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, sender)
        .unwrap()
    else {
        panic!("expected AF_NETLINK getsockname");
    };
    assert_ne!(sender_pid, 0, "sender must be auto-bound on sendto");

    let expected_src = Some(LinuxSockAddr::Netlink {
        pid: sender_pid,
        groups: RTMGRP_IPV4_IFADDR,
    });

    for rx_fd in [rx_bind, rx_opt] {
        assert!(
            sb.vfs
                .poll_readiness(&sb.thread, &sb.fds, rx_fd)
                .unwrap()
                .contains(PollEvents::IN),
            "subscribed netlink receiver must be POLLIN"
        );
        let mut buf = [0u8; 128];
        let (len, src, flags) = sb
            .net
            .recvfrom(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                rx_fd,
                &mut buf,
                MsgFlags::EMPTY,
            )
            .unwrap();
        assert_eq!(&buf[..len], payload);
        assert_eq!(src, expected_src);
        assert_eq!(flags, MsgFlags::EMPTY);
    }

    // Unsubscribed receiver gets EAGAIN.
    let mut buf = [0u8; 128];
    assert_eq!(
        sb.net.recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            rx_unsub,
            &mut buf,
            MsgFlags::EMPTY,
        ),
        Err(Errno::EAGAIN)
    );

    // Subscribing the sender itself to RTMGRP_IPV4_IFADDR also delivers multicast to self
    // when dst_pid == 0 (matching Linux netlink_broadcast_filtered).
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sender,
            SOL_NETLINK,
            NETLINK_ADD_MEMBERSHIP,
            &RTNLGRP_IPV4_IFADDR.to_ne_bytes(),
        )
        .unwrap();
    let self_payload = b"self-multicast";
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sender,
            self_payload,
            MsgFlags::EMPTY,
            Some(&dst),
        )
        .unwrap();
    let (len, src, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sender,
            &mut buf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(&buf[..len], self_payload);
    assert_eq!(src, expected_src);
}

#[test]
fn netlink_route_user_unicast_delivers_to_target_and_rejects_unknown_pid() {
    let sb = TestSandbox::new();

    let peer_a = sb.netlink_socket();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            peer_a,
            &LinuxSockAddr::Netlink { pid: 0, groups: 0 },
        )
        .unwrap();
    let LinuxSockAddr::Netlink { pid: pid_a, .. } = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, peer_a)
        .unwrap()
    else {
        panic!("expected AF_NETLINK");
    };

    let peer_b = sb.netlink_socket();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            peer_b,
            &LinuxSockAddr::Netlink { pid: 0, groups: 0 },
        )
        .unwrap();

    let sender = sb.netlink_socket();
    let msg = b"direct-peer-unicast";
    let sent = sb
        .net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sender,
            msg,
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Netlink {
                pid: pid_a,
                groups: 0,
            }),
        )
        .unwrap();
    assert_eq!(sent, msg.len());

    let LinuxSockAddr::Netlink {
        pid: sender_pid, ..
    } = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, sender)
        .unwrap()
    else {
        panic!("expected AF_NETLINK");
    };
    assert_ne!(sender_pid, 0);

    let mut buf = [0u8; 64];
    let (n, src, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            peer_a,
            &mut buf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(&buf[..n], msg);
    assert_eq!(
        src,
        Some(LinuxSockAddr::Netlink {
            pid: sender_pid,
            groups: 0,
        })
    );

    // Other peer received nothing.
    assert_eq!(
        sb.net.recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            peer_b,
            &mut buf,
            MsgFlags::EMPTY,
        ),
        Err(Errno::EAGAIN)
    );

    // Unknown dst_pid returns ECONNREFUSED.
    let err = sb
        .net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sender,
            msg,
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Netlink {
                pid: 0x0bad_f00d,
                groups: 0,
            }),
        )
        .unwrap_err();
    assert_eq!(err, net_errno::ECONNREFUSED);

    // Connected netlink peer send (dest = None) also delivers unicast.
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sender,
            &LinuxSockAddr::Netlink {
                pid: pid_a,
                groups: 0,
            },
        )
        .unwrap();
    assert_eq!(
        sb.net
            .getpeername(&sb.vfs, &sb.thread, &sb.fds, sender)
            .unwrap(),
        LinuxSockAddr::Netlink {
            pid: pid_a,
            groups: 0,
        }
    );
    let msg2 = b"connected-unicast";
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sender,
            msg2,
            MsgFlags::EMPTY,
            None,
        )
        .unwrap();
    let (n2, src2, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            peer_a,
            &mut buf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(&buf[..n2], msg2);
    assert_eq!(
        src2,
        Some(LinuxSockAddr::Netlink {
            pid: sender_pid,
            groups: 0,
        })
    );
}

#[test]
fn netlink_route_combined_unicast_and_multicast_no_duplicate() {
    let sb = TestSandbox::new();

    // Target peer is ALSO subscribed to RTMGRP_IPV4_IFADDR.
    let target = sb.netlink_socket();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            target,
            &LinuxSockAddr::Netlink {
                pid: 0,
                groups: RTMGRP_IPV4_IFADDR,
            },
        )
        .unwrap();
    let LinuxSockAddr::Netlink {
        pid: target_pid, ..
    } = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, target)
        .unwrap()
    else {
        panic!("expected AF_NETLINK");
    };

    // Another group subscriber.
    let other_sub = sb.netlink_socket();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            other_sub,
            &LinuxSockAddr::Netlink {
                pid: 0,
                groups: RTMGRP_IPV4_IFADDR,
            },
        )
        .unwrap();

    // Unsubscribed socket.
    let unsub = sb.netlink_socket();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            unsub,
            &LinuxSockAddr::Netlink { pid: 0, groups: 0 },
        )
        .unwrap();

    let sender = sb.netlink_socket();
    let payload = b"combined-uni-and-mcast";
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            sender,
            payload,
            MsgFlags::EMPTY,
            Some(&LinuxSockAddr::Netlink {
                pid: target_pid,
                groups: RTMGRP_IPV4_IFADDR,
            }),
        )
        .unwrap();

    let LinuxSockAddr::Netlink {
        pid: sender_pid, ..
    } = sb
        .net
        .getsockname(&sb.vfs, &sb.thread, &sb.fds, sender)
        .unwrap()
    else {
        panic!("expected AF_NETLINK");
    };

    let mut buf = [0u8; 64];
    // Target receives ONCE (no duplicate).
    let (n, src, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            target,
            &mut buf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(&buf[..n], payload);
    assert_eq!(
        src,
        Some(LinuxSockAddr::Netlink {
            pid: sender_pid,
            groups: RTMGRP_IPV4_IFADDR,
        })
    );
    assert_eq!(
        sb.net.recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            target,
            &mut buf,
            MsgFlags::EMPTY,
        ),
        Err(Errno::EAGAIN),
        "target peer must not receive a duplicate message"
    );

    // Other subscriber also receives once.
    let (n2, src2, _) = sb
        .net
        .recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            other_sub,
            &mut buf,
            MsgFlags::EMPTY,
        )
        .unwrap();
    assert_eq!(&buf[..n2], payload);
    assert_eq!(
        src2,
        Some(LinuxSockAddr::Netlink {
            pid: sender_pid,
            groups: RTMGRP_IPV4_IFADDR,
        })
    );

    // Unsubscribed socket receives nothing.
    assert_eq!(
        sb.net.recvfrom(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            unsub,
            &mut buf,
            MsgFlags::EMPTY,
        ),
        Err(Errno::EAGAIN)
    );
}

#[test]
fn netlink_route_kernel_requests_unchanged() {
    let sb = TestSandbox::new();
    let fd = sb.netlink_socket();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            &LinuxSockAddr::Netlink { pid: 0, groups: 0 },
        )
        .unwrap();

    let kernel_dst = LinuxSockAddr::Netlink { pid: 0, groups: 0 };
    for (req_type, expected_reply, seq) in [
        (RTM_GETLINK, RTM_NEWLINK, 10),
        (RTM_GETADDR, RTM_NEWADDR, 11),
        (RTM_GETROUTE, RTM_NEWROUTE, 12),
    ] {
        let mut req = NetlinkMsgBuilder::new(req_type, NLM_F_REQUEST | NLM_F_DUMP, seq, 0);
        req.push_payload(&[AF_UNSPEC as u8]);
        let wire = req.finish();
        assert_eq!(
            sb.net
                .sendto(
                    &sb.vfs,
                    &sb.thread,
                    &sb.fds,
                    fd,
                    &wire,
                    MsgFlags::EMPTY,
                    Some(&kernel_dst),
                )
                .unwrap(),
            wire.len()
        );

        let mut rx = vec![0u8; 4096];
        let mut saw_expected = false;
        loop {
            match sb
                .net
                .recvfrom(&sb.vfs, &sb.thread, &sb.fds, fd, &mut rx, MsgFlags::EMPTY)
            {
                Ok((n, src, _)) => {
                    assert_eq!(src, Some(kernel_dst.clone()));
                    let msgs = parse_netlink_messages(&rx[..n]).unwrap();
                    if msgs.iter().any(|m| m.header.nlmsg_type == expected_reply) {
                        saw_expected = true;
                    }
                }
                Err(Errno::EAGAIN) => break,
                Err(e) => panic!("unexpected recvfrom error: {e:?}"),
            }
        }
        assert!(
            saw_expected,
            "expected reply type {expected_reply} for request {req_type}"
        );
    }
}

#[test]
fn icmp_ping_socket_ip_pktinfo_cmsg_and_toggle() {
    let sb = TestSandbox::new();
    let fd = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            i32::from(AF_INET),
            SOCK_DGRAM,
            IPPROTO_ICMP,
        )
        .unwrap();

    // Default IP_PKTINFO is 0.
    let mut opt_buf = [0u8; 4];
    let n = sb
        .net
        .getsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            IPPROTO_IP,
            IP_PKTINFO,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(n, 4);
    assert_eq!(i32::from_ne_bytes(opt_buf), 0);

    // Enable IP_PKTINFO = 1 and verify getsockopt reflects it.
    let one = 1i32.to_ne_bytes();
    sb.net
        .setsockopt(
            &sb.vfs, &sb.thread, &sb.fds, fd, IPPROTO_IP, IP_PKTINFO, &one,
        )
        .unwrap();
    sb.net
        .getsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            IPPROTO_IP,
            IP_PKTINFO,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf), 1);

    // Send ICMPv4 Echo Request to 127.0.0.1.
    let echo_req = [8u8, 0, 0, 0, 0, 0, 0, 7, b'p', b'i', b'n', b'g'];
    let dst = LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 0);
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                fd,
                &echo_req,
                MsgFlags::EMPTY,
                Some(&dst),
            )
            .unwrap(),
        echo_req.len()
    );

    // Peek first, then consume: both must carry exact IP_PKTINFO cmsg.
    for flags in [MsgFlags::PEEK, MsgFlags::EMPTY] {
        let mut rx = [0u8; 64];
        let out = sb
            .net
            .recvmsg(&sb.vfs, &sb.thread, &sb.fds, fd, &mut rx, flags, 0)
            .unwrap();
        assert_eq!(out.bytes, echo_req.len());
        assert_eq!(rx[0], 0); // ICMP_ECHOREPLY
        assert_eq!(&rx[8..out.bytes], b"ping");

        let pktinfo = out
            .extra_cmsgs
            .iter()
            .find_map(|c| match c {
                LinuxCmsg::Raw {
                    level,
                    cmsg_type,
                    data,
                } if *level == IPPROTO_IP && *cmsg_type == IP_PKTINFO => Some(data.as_slice()),
                _ => None,
            })
            .expect("expected SOL_IP/IP_PKTINFO cmsg");
        assert_eq!(pktinfo.len(), 12);
        let ipi_ifindex = i32::from_ne_bytes(pktinfo[0..4].try_into().unwrap());
        let ipi_spec_dst: [u8; 4] = pktinfo[4..8].try_into().unwrap();
        let ipi_addr: [u8; 4] = pktinfo[8..12].try_into().unwrap();
        assert_eq!(ipi_ifindex, 1, "loopback ifindex must be 1");
        assert_eq!(ipi_spec_dst, [127, 0, 0, 1]);
        assert_eq!(ipi_addr, [127, 0, 0, 1]);
    }

    // Disable IP_PKTINFO = 0: next reply must NOT emit IP_PKTINFO cmsg.
    let zero = 0i32.to_ne_bytes();
    sb.net
        .setsockopt(
            &sb.vfs, &sb.thread, &sb.fds, fd, IPPROTO_IP, IP_PKTINFO, &zero,
        )
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            &echo_req,
            MsgFlags::EMPTY,
            Some(&dst),
        )
        .unwrap();
    let mut rx = [0u8; 64];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            &mut rx,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(out.bytes, echo_req.len());
    assert!(
        !out.extra_cmsgs.iter().any(|c| matches!(
            c,
            LinuxCmsg::Raw { level, cmsg_type, .. }
                if *level == IPPROTO_IP && *cmsg_type == IP_PKTINFO
        )),
        "IP_PKTINFO cmsg must not be emitted when IP_PKTINFO == 0"
    );
}

#[test]
fn icmpv6_ping_socket_ipv6_recvpktinfo_cmsg_and_toggle() {
    let sb = TestSandbox::new();
    let fd = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            i32::from(AF_INET6),
            SOCK_DGRAM,
            IPPROTO_ICMPV6,
        )
        .unwrap();

    // Default IPV6_RECVPKTINFO is 0.
    let mut opt_buf = [0u8; 4];
    sb.net
        .getsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            IPPROTO_IPV6,
            IPV6_RECVPKTINFO,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf), 0);

    // Enable IPV6_RECVPKTINFO = 1.
    let one = 1i32.to_ne_bytes();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            IPPROTO_IPV6,
            IPV6_RECVPKTINFO,
            &one,
        )
        .unwrap();
    sb.net
        .getsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            IPPROTO_IPV6,
            IPV6_RECVPKTINFO,
            &mut opt_buf,
        )
        .unwrap();
    assert_eq!(i32::from_ne_bytes(opt_buf), 1);

    let echo6_req = [128u8, 0, 0, 0, 0, 0, 0, 9, b'v', b'6'];
    let dst = LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 0, 0, 0);
    assert_eq!(
        sb.net
            .sendto(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                fd,
                &echo6_req,
                MsgFlags::EMPTY,
                Some(&dst),
            )
            .unwrap(),
        echo6_req.len()
    );

    let mut rx = [0u8; 64];
    let out = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            &mut rx,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(out.bytes, echo6_req.len());
    assert_eq!(rx[0], 129); // ICMP6_ECHO_REPLY
    assert_eq!(&rx[8..out.bytes], b"v6");

    let pktinfo6 = out
        .extra_cmsgs
        .iter()
        .find_map(|c| match c {
            LinuxCmsg::Raw {
                level,
                cmsg_type,
                data,
            } if *level == IPPROTO_IPV6 && *cmsg_type == IPV6_PKTINFO => Some(data.as_slice()),
            _ => None,
        })
        .expect("expected SOL_IPV6/IPV6_PKTINFO cmsg");
    assert_eq!(pktinfo6.len(), 20);
    let ipi6_addr: [u8; 16] = pktinfo6[0..16].try_into().unwrap();
    let ipi6_ifindex = u32::from_ne_bytes(pktinfo6[16..20].try_into().unwrap());
    assert_eq!(ipi6_addr, Ipv6Addr::LOCALHOST.octets());
    assert_eq!(ipi6_ifindex, 1, "IPv6 loopback ifindex must be 1");

    // Disable IPV6_RECVPKTINFO = 0: next reply must NOT emit IPV6_PKTINFO cmsg.
    let zero = 0i32.to_ne_bytes();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            IPPROTO_IPV6,
            IPV6_RECVPKTINFO,
            &zero,
        )
        .unwrap();
    sb.net
        .sendto(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            &echo6_req,
            MsgFlags::EMPTY,
            Some(&dst),
        )
        .unwrap();
    let out2 = sb
        .net
        .recvmsg(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            fd,
            &mut rx,
            MsgFlags::EMPTY,
            0,
        )
        .unwrap();
    assert_eq!(out2.bytes, echo6_req.len());
    assert!(
        !out2.extra_cmsgs.iter().any(|c| matches!(
            c,
            LinuxCmsg::Raw { level, cmsg_type, .. }
                if *level == IPPROTO_IPV6 && *cmsg_type == IPV6_PKTINFO
        )),
        "IPV6_PKTINFO cmsg must not be emitted when IPV6_RECVPKTINFO == 0"
    );
}
