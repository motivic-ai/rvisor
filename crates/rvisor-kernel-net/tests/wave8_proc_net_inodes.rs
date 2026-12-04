#![forbid(unsafe_code)]

//! Wave 8b tests verifying `/proc/net/{udp,udp6,tcp,tcp6,unix}` socket inode alignment
//! with `vfs.fstat(...)` (`st_ino`), UDP bound/unbound visibility, IPv6 unconnected remote
//! address formatting, slot-recycle inode freshness, and direct-stack fallback inodes.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{AttrTree, FdTable, MemFs, MountFlags, OpenFlags, Vfs};
use rvisor_kernel_net::abi::{AF_INET, AF_INET6, AF_UNIX, SOCK_DGRAM, SOCK_STREAM};
use rvisor_kernel_net::addr::JobId;
use rvisor_kernel_net::procfs::{format_proc_net_udp, format_proc_net_udp6};
use rvisor_kernel_net::sockabi::LinuxSockAddr;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::SocketAddr;
use rvisor_kernel_net::unix::UnixTable;
use rvisor_kernel_net::unix::types::{UnixAddr, UnixSockType};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};

// ---------------------------------------------------------------------------
// Minimal safe TestHost & TestSandbox
// ---------------------------------------------------------------------------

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
    _proc_net: AttrTree,
    _proc_sys_net: AttrTree,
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
        let (_proc_net, _proc_sys_net) = net.mount_proc_net(&vfs, &thread, fs_ctx).unwrap();
        Self {
            _domain: domain,
            vfs,
            _root_mem: root_mem,
            _proc_net,
            _proc_sys_net,
            thread,
            fs_ctx,
            fds,
            net,
        }
    }

    fn fstat_ino(&self, fd: u32) -> u64 {
        self.vfs.fstat(&self.thread, &self.fds, fd).unwrap().ino
    }

    fn read_all(&self, path: &[u8]) -> String {
        let fd = self
            .vfs
            .open(
                &self.thread,
                self.fs_ctx,
                &self.fds,
                path,
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        let mut out = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            let n = self
                .vfs
                .read(&self.thread, &self.fds, fd, &mut chunk)
                .unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
        }
        self.vfs.close(&self.thread, &self.fds, fd).unwrap();
        String::from_utf8(out).unwrap()
    }
}

/// Parse `(local_addr_hex_port, rem_addr_hex_port, state_hex, inode)` from `/proc/net/{tcp,tcp6,udp,udp6}`.
fn parse_inet_proc_rows(txt: &str) -> Vec<(String, String, String, u64)> {
    txt.lines()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let cols: Vec<&str> = l.split_whitespace().collect();
            assert!(
                cols.len() >= 10,
                "expected >= 10 columns in /proc/net/* row, got {cols:?}"
            );
            let inode: u64 = cols[9].parse().expect("inode column must be u64");
            (
                cols[1].to_string(),
                cols[2].to_string(),
                cols[3].to_string(),
                inode,
            )
        })
        .collect()
}

/// Parse `(inode, optional_path)` from `/proc/net/unix`.
fn parse_unix_proc_rows(txt: &str) -> Vec<(u64, Option<String>)> {
    txt.lines()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let cols: Vec<&str> = l.split_whitespace().collect();
            assert!(
                cols.len() >= 7,
                "expected >= 7 columns in /proc/net/unix row, got {cols:?}"
            );
            let inode: u64 = cols[6].parse().expect("unix inode column must be u64");
            let path = cols.get(7).map(|s| (*s).to_string());
            (inode, path)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn proc_net_udp_headers_match_linux_exact_padding() {
    let expected_v4 = "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops            \n";
    assert_eq!(expected_v4.len(), 128);
    assert_eq!(format_proc_net_udp(&[]), expected_v4);

    let expected_v6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n";
    assert_eq!(expected_v6.len(), 163);
    assert_eq!(format_proc_net_udp6(&[]), expected_v6);
}

#[test]
fn proc_net_udp_and_udp6_inodes_match_fstat_and_hide_unbound() {
    let sb = TestSandbox::new(801);

    let u4 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    let u6 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET6 as i32, SOCK_DGRAM, 0)
        .unwrap();
    let ino4 = sb.fstat_ino(u4);
    let ino6 = sb.fstat_ino(u6);
    assert_ne!(ino4, 0);
    assert_ne!(ino6, 0);
    assert_ne!(ino4, ino6);

    // Unbound UDP sockets must not appear in /proc/net/udp or /proc/net/udp6.
    assert!(parse_inet_proc_rows(&sb.read_all(b"/proc/net/udp")).is_empty());
    assert!(parse_inet_proc_rows(&sb.read_all(b"/proc/net/udp6")).is_empty());

    // Bind both sockets and verify exact fstat inode alignment & unconnected state (07).
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            u4,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 5353),
        )
        .unwrap();
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            u6,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 5354, 0, 0),
        )
        .unwrap();

    let rows4 = parse_inet_proc_rows(&sb.read_all(b"/proc/net/udp"));
    assert_eq!(rows4.len(), 1);
    assert_eq!(rows4[0].0, "0100007F:14E9");
    assert_eq!(rows4[0].1, "00000000:0000");
    assert_eq!(rows4[0].2, "07");
    assert_eq!(rows4[0].3, ino4);

    let rows6 = parse_inet_proc_rows(&sb.read_all(b"/proc/net/udp6"));
    assert_eq!(rows6.len(), 1);
    assert_eq!(rows6[0].0, "00000000000000000000000001000000:14EA");
    assert_eq!(rows6[0].1, "00000000000000000000000000000000:0000");
    assert_eq!(rows6[0].2, "07");
    assert_eq!(rows6[0].3, ino6);

    // Connect UDPv4 socket -> state becomes 01, inode remains identical.
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            u4,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 9999),
        )
        .unwrap();
    let rows4_conn = parse_inet_proc_rows(&sb.read_all(b"/proc/net/udp"));
    assert_eq!(rows4_conn.len(), 1);
    assert_eq!(rows4_conn[0].1, "0100007F:270F");
    assert_eq!(rows4_conn[0].2, "01");
    assert_eq!(rows4_conn[0].3, ino4);

    // Close u4 -> removed from /proc/net/udp.
    sb.vfs.close(&sb.thread, &sb.fds, u4).unwrap();
    assert!(parse_inet_proc_rows(&sb.read_all(b"/proc/net/udp")).is_empty());

    // Reopen UDPv4 in recycled slot -> gets a brand new inode matching fstat (not stale ino4).
    let u4_new = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_DGRAM, 0)
        .unwrap();
    let ino4_new = sb.fstat_ino(u4_new);
    assert_ne!(ino4_new, ino4);
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            u4_new,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 5355),
        )
        .unwrap();
    let rows4_new = parse_inet_proc_rows(&sb.read_all(b"/proc/net/udp"));
    assert_eq!(rows4_new.len(), 1);
    assert_eq!(rows4_new[0].3, ino4_new);

    sb.vfs.close(&sb.thread, &sb.fds, u4_new).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, u6).unwrap();
}

#[test]
fn proc_net_tcp_and_tcp6_inodes_match_fstat_for_listen_connect_and_accept() {
    let sb = TestSandbox::new(802);

    // --- IPv4 TCP listener + client connect + server accept4 ---
    let l4 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    let l4_ino = sb.fstat_ino(l4);
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            l4,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 18080),
        )
        .unwrap();
    sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, l4, 8).unwrap();

    let rows_listen = parse_inet_proc_rows(&sb.read_all(b"/proc/net/tcp"));
    assert_eq!(rows_listen.len(), 1);
    assert_eq!(rows_listen[0].2, "0A");
    assert_eq!(rows_listen[0].3, l4_ino);

    let c4 = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_INET as i32, SOCK_STREAM, 0)
        .unwrap();
    let c4_ino = sb.fstat_ino(c4);
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            c4,
            &LinuxSockAddr::Inet(Ipv4Addr::LOCALHOST, 18080),
        )
        .unwrap();
    let (s4, _) = sb.net.accept4(&sb.vfs, &sb.thread, &sb.fds, l4, 0).unwrap();
    let s4_ino = sb.fstat_ino(s4);
    assert_ne!(l4_ino, c4_ino);
    assert_ne!(l4_ino, s4_ino);
    assert_ne!(c4_ino, s4_ino);

    let rows_v4 = parse_inet_proc_rows(&sb.read_all(b"/proc/net/tcp"));
    let inos_v4: Vec<u64> = rows_v4.iter().map(|r| r.3).collect();
    assert!(
        inos_v4.contains(&l4_ino),
        "listener inode missing: {rows_v4:?}"
    );
    assert!(
        inos_v4.contains(&c4_ino),
        "client inode missing: {rows_v4:?}"
    );
    assert!(
        inos_v4.contains(&s4_ino),
        "accepted inode missing: {rows_v4:?}"
    );

    // --- IPv6 TCP listener + client connect + server accept4 ---
    let l6 = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET6 as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    let l6_ino = sb.fstat_ino(l6);
    sb.net
        .bind(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            l6,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 18086, 0, 0),
        )
        .unwrap();
    sb.net.listen(&sb.vfs, &sb.thread, &sb.fds, l6, 8).unwrap();

    let c6 = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_INET6 as i32,
            SOCK_STREAM,
            0,
        )
        .unwrap();
    let c6_ino = sb.fstat_ino(c6);
    sb.net
        .connect(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            c6,
            &LinuxSockAddr::Inet6(Ipv6Addr::LOCALHOST, 18086, 0, 0),
        )
        .unwrap();
    let (s6, _) = sb.net.accept4(&sb.vfs, &sb.thread, &sb.fds, l6, 0).unwrap();
    let s6_ino = sb.fstat_ino(s6);

    let rows_v6 = parse_inet_proc_rows(&sb.read_all(b"/proc/net/tcp6"));
    let inos_v6: Vec<u64> = rows_v6.iter().map(|r| r.3).collect();
    assert!(
        inos_v6.contains(&l6_ino),
        "v6 listener inode missing: {rows_v6:?}"
    );
    assert!(
        inos_v6.contains(&c6_ino),
        "v6 client inode missing: {rows_v6:?}"
    );
    assert!(
        inos_v6.contains(&s6_ino),
        "v6 accepted inode missing: {rows_v6:?}"
    );

    // Close listeners and verify they disappear from /proc/net/tcp{,6}.
    sb.vfs.close(&sb.thread, &sb.fds, l4).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, l6).unwrap();
    let rows_v4_after = parse_inet_proc_rows(&sb.read_all(b"/proc/net/tcp"));
    assert!(!rows_v4_after.iter().any(|r| r.3 == l4_ino));
    let rows_v6_after = parse_inet_proc_rows(&sb.read_all(b"/proc/net/tcp6"));
    assert!(!rows_v6_after.iter().any(|r| r.3 == l6_ino));

    sb.vfs.close(&sb.thread, &sb.fds, c4).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s4).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, c6).unwrap();
    sb.vfs.close(&sb.thread, &sb.fds, s6).unwrap();
}

#[test]
fn proc_net_unix_inodes_match_fstat() {
    let sb = TestSandbox::new(803);

    let listener = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let listener_ino = sb.fstat_ino(listener);
    let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"wave8b-inode-test").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
        .unwrap();

    let client = sb
        .net
        .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
        .unwrap();
    let client_ino = sb.fstat_ino(client);
    sb.net
        .connect(&sb.vfs, &sb.thread, &sb.fds, client, &addr)
        .unwrap();
    let (accepted, _) = sb
        .net
        .accept4(&sb.vfs, &sb.thread, &sb.fds, listener, 0)
        .unwrap();
    let accepted_ino = sb.fstat_ino(accepted);

    let (pair_a, pair_b) = sb
        .net
        .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
        .unwrap();
    let pair_a_ino = sb.fstat_ino(pair_a);
    let pair_b_ino = sb.fstat_ino(pair_b);

    let rows = parse_unix_proc_rows(&sb.read_all(b"/proc/net/unix"));
    let inos: Vec<u64> = rows.iter().map(|r| r.0).collect();
    for expected in [
        listener_ino,
        client_ino,
        accepted_ino,
        pair_a_ino,
        pair_b_ino,
    ] {
        assert!(
            inos.contains(&expected),
            "expected unix fstat inode {expected} in /proc/net/unix rows: {rows:?}"
        );
    }

    for fd in [listener, client, accepted, pair_a, pair_b] {
        sb.vfs.close(&sb.thread, &sb.fds, fd).unwrap();
    }
    assert!(parse_unix_proc_rows(&sb.read_all(b"/proc/net/unix")).is_empty());
}

#[test]
fn proc_net_direct_stack_fallback_inodes_are_nonzero() {
    let stack = NetStack::new_default(JobId::new(1, 804));

    let l4 = stack.tcp_socket(AF_INET).unwrap();
    stack
        .tcp_bind(l4, SocketAddr::v4(127, 0, 0, 1, 19001))
        .unwrap();
    stack.tcp_listen(l4, 4).unwrap();

    let l6 = stack.tcp_socket(AF_INET6).unwrap();
    stack
        .tcp_bind(l6, SocketAddr::new(IpAddrBytes::LOOPBACK_V6, 19002))
        .unwrap();
    stack.tcp_listen(l6, 4).unwrap();

    let u4 = stack.udp_socket(AF_INET).unwrap();
    stack
        .udp_bind(u4, SocketAddr::v4(127, 0, 0, 1, 19003))
        .unwrap();

    let u6 = stack.udp_socket(AF_INET6).unwrap();
    stack
        .udp_bind(u6, SocketAddr::new(IpAddrBytes::LOOPBACK_V6, 19004))
        .unwrap();

    let tcp_rows = parse_inet_proc_rows(&stack.proc_net_tcp());
    assert_eq!(tcp_rows.len(), 1);
    assert_ne!(tcp_rows[0].3, 0);

    let tcp6_rows = parse_inet_proc_rows(&stack.proc_net_tcp6());
    assert_eq!(tcp6_rows.len(), 1);
    assert_ne!(tcp6_rows[0].3, 0);

    let udp_rows = parse_inet_proc_rows(&stack.proc_net_udp());
    assert_eq!(udp_rows.len(), 1);
    assert_ne!(udp_rows[0].3, 0);

    let udp6_rows = parse_inet_proc_rows(&stack.proc_net_udp6());
    assert_eq!(udp6_rows.len(), 1);
    assert_ne!(udp6_rows[0].3, 0);

    let unix = UnixTable::new();
    let _ep = unix
        .socket(UnixSockType::Stream, Default::default())
        .unwrap();
    let unix_rows = parse_unix_proc_rows(&unix.proc_net_unix());
    assert_eq!(unix_rows.len(), 1);
    assert_ne!(unix_rows[0].0, 0);
}
