use super::l2_shim::*;
use super::*;

use core::sync::atomic::{AtomicUsize, Ordering};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    AddressConfig, DNS_TYPE_AAAA, EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory,
    ManualClock, MockUpstreamResolver, RateLimits, SandboxRegistration, Switch, SwitchConfig,
    TunnelTransport, UdpTunnelTransport, build_dns_query, build_ipv6_udp_packet, parse_ip_packet,
};

use crate::mem::GuestAddress;
use crate::mmio::{
    MmioTransport, REG_CONFIG, REG_DEVICE_FEATURES, REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID,
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS,
    STATUS_ACKNOWLEDGE, STATUS_DEVICE_NEEDS_RESET, STATUS_DRIVER, STATUS_DRIVER_OK,
    STATUS_FEATURES_OK, VIRTIO_F_VERSION_1,
};
use crate::queue::VIRTQ_DESC_F_WRITE;

const RAM_BASE: u64 = 0x1000_0000;
const RAM_SIZE: usize = 512 * 1024;
const Q_SIZE: u16 = 16;

const RX_DESC: u64 = RAM_BASE + 0x1000;
const RX_AVAIL: u64 = RAM_BASE + 0x2000;
const RX_USED: u64 = RAM_BASE + 0x3000;
const TX_DESC: u64 = RAM_BASE + 0x4000;
const TX_AVAIL: u64 = RAM_BASE + 0x5000;
const TX_USED: u64 = RAM_BASE + 0x6000;
const BUF_BASE: u64 = RAM_BASE + 0x10000;

struct TestIrq {
    used: AtomicUsize,
    config: AtomicUsize,
}

impl TestIrq {
    fn new() -> Self {
        Self {
            used: AtomicUsize::new(0),
            config: AtomicUsize::new(0),
        }
    }
}

impl Interrupt for TestIrq {
    fn signal_used_queue(&self) {
        self.used.fetch_add(1, Ordering::AcqRel);
    }

    fn signal_config_change(&self) {
        self.config.fetch_add(1, Ordering::AcqRel);
    }
}

fn test_mem() -> GuestMemory {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(RAM_SIZE).expect("alloc guest RAM");
    let ram = GuestRam::map(&registry, region.id).expect("map guest RAM");
    let _ = host.release_region(region.id);
    GuestMemory::new(vec![(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("GuestMemory")
}

fn write_u32(t: &mut MmioTransport, mem: &GuestMemory, irq: &TestIrq, off: u64, val: u32) {
    t.write(off, &val.to_le_bytes(), mem, irq);
}

fn read_u32(t: &mut MmioTransport, off: u64) -> u32 {
    let mut buf = [0u8; 4];
    t.read(off, &mut buf);
    u32::from_le_bytes(buf)
}

fn setup_transport(dev: Net<Box<dyn NetBackend>>, mem: &GuestMemory) -> (MmioTransport, TestIrq) {
    let mut t = MmioTransport::new(Box::new(dev)).expect("MmioTransport::new");
    let irq = TestIrq::new();

    assert_eq!(read_u32(&mut t, REG_DEVICE_ID), VIRTIO_ID_NET);
    write_u32(&mut t, mem, &irq, REG_STATUS, STATUS_ACKNOWLEDGE);
    write_u32(
        &mut t,
        mem,
        &irq,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
    );

    write_u32(&mut t, mem, &irq, REG_DEVICE_FEATURES_SEL, 0);
    let feat_lo = read_u32(&mut t, REG_DEVICE_FEATURES);
    write_u32(&mut t, mem, &irq, REG_DEVICE_FEATURES_SEL, 1);
    let feat_hi = read_u32(&mut t, REG_DEVICE_FEATURES);
    let offered = u64::from(feat_lo) | (u64::from(feat_hi) << 32);
    assert_eq!(
        offered,
        VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | VIRTIO_NET_F_MTU
    );

    write_u32(&mut t, mem, &irq, REG_DRIVER_FEATURES_SEL, 0);
    write_u32(&mut t, mem, &irq, REG_DRIVER_FEATURES, feat_lo);
    write_u32(&mut t, mem, &irq, REG_DRIVER_FEATURES_SEL, 1);
    write_u32(&mut t, mem, &irq, REG_DRIVER_FEATURES, feat_hi);

    write_u32(
        &mut t,
        mem,
        &irq,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    assert_ne!(read_u32(&mut t, REG_STATUS) & STATUS_FEATURES_OK, 0);

    for (q_idx, desc, avail, used) in [
        (NET_RX_QUEUE as u32, RX_DESC, RX_AVAIL, RX_USED),
        (NET_TX_QUEUE as u32, TX_DESC, TX_AVAIL, TX_USED),
    ] {
        write_u32(&mut t, mem, &irq, REG_QUEUE_SEL, q_idx);
        write_u32(&mut t, mem, &irq, REG_QUEUE_NUM, u32::from(Q_SIZE));
        write_u32(&mut t, mem, &irq, REG_QUEUE_DESC_LOW, desc as u32);
        write_u32(&mut t, mem, &irq, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
        write_u32(&mut t, mem, &irq, REG_QUEUE_DRIVER_LOW, avail as u32);
        write_u32(
            &mut t,
            mem,
            &irq,
            REG_QUEUE_DRIVER_HIGH,
            (avail >> 32) as u32,
        );
        write_u32(&mut t, mem, &irq, REG_QUEUE_DEVICE_LOW, used as u32);
        write_u32(
            &mut t,
            mem,
            &irq,
            REG_QUEUE_DEVICE_HIGH,
            (used >> 32) as u32,
        );
        write_u32(&mut t, mem, &irq, REG_QUEUE_READY, 1);
        assert_eq!(read_u32(&mut t, REG_QUEUE_READY), 1);
    }

    write_u32(
        &mut t,
        mem,
        &irq,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
    assert!(t.is_active());
    (t, irq)
}

fn write_desc(
    mem: &GuestMemory,
    desc_base: u64,
    idx: u16,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) {
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&addr.to_le_bytes());
    raw[8..12].copy_from_slice(&len.to_le_bytes());
    raw[12..14].copy_from_slice(&flags.to_le_bytes());
    raw[14..16].copy_from_slice(&next.to_le_bytes());
    mem.write(GuestAddress(desc_base + u64::from(idx) * 16), &raw)
        .expect("write desc");
}

fn post_avail(mem: &GuestMemory, avail_base: u64, avail_idx: &mut u16, head: u16) {
    let slot = u64::from(*avail_idx % Q_SIZE);
    mem.store_u16(
        GuestAddress(avail_base + 4 + slot * 2),
        head,
        Ordering::Relaxed,
    )
    .expect("write avail ring");
    *avail_idx = avail_idx.wrapping_add(1);
    mem.store_u16(GuestAddress(avail_base + 2), *avail_idx, Ordering::Release)
        .expect("write avail idx");
}

fn pop_used(mem: &GuestMemory, used_base: u64, last_used: &mut u16) -> Option<(u16, u32)> {
    let used_idx = mem
        .load_u16(GuestAddress(used_base + 2), Ordering::Acquire)
        .expect("read used idx");
    if used_idx == *last_used {
        return None;
    }
    let slot = u64::from(*last_used % Q_SIZE);
    let elem_addr = GuestAddress(used_base + 4 + slot * 8);
    let id = mem.load_u32(elem_addr, Ordering::Relaxed).expect("read id") as u16;
    let len = mem
        .load_u32(GuestAddress(elem_addr.raw() + 4), Ordering::Relaxed)
        .expect("read len");
    *last_used = last_used.wrapping_add(1);
    Some((id, len))
}

fn make_switch() -> (Switch, Arc<InMemoryAliasDirectory>) {
    let transport: Arc<dyn TunnelTransport> = Arc::new(
        UdpTunnelTransport::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .expect("bind udp tunnel"),
    );
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(MockUpstreamResolver::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cfg = SwitchConfig::new(1, 0, [0x11; 32], [0x22; 32]);
    let sw = Switch::new(
        cfg,
        transport,
        locations,
        aliases.clone(),
        upstream,
        clock,
        None,
    )
    .expect("Switch::new");
    (sw, aliases)
}

fn register_port(sw: &Switch, job_seq: u64, port: Arc<SharedMemNicPort>) -> Ipv6Addr {
    sw.register_sandbox(SandboxRegistration {
        job_id: JobId {
            shard: 0,
            sequence: job_seq,
        },
        tenant_id: 1,
        network_id: 42,
        epoch: PlacementEpoch(1),
        lease_deadline_ms: 1_000_000,
        egress_blocks: Vec::new(),
        dedicated_ingress_ips: Vec::new(),
        egress_policy: EgressPolicy::deny_all(),
        rate_limits: RateLimits::UNLIMITED,
        nic: port,
        imported_state: None,
    })
    .expect("register_sandbox")
}

#[test]
fn config_validation_and_config_space() {
    let (_, backend) = ShmNicBackend::pair().expect("pair");
    let bad_zero = NetConfig {
        mac: [0; 6],
        ..NetConfig::default()
    };
    assert!(bad_zero.validate().is_err());

    let bad_mcast = NetConfig {
        mac: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
        ..NetConfig::default()
    };
    assert!(bad_mcast.validate().is_err());

    let bad_mtu = NetConfig {
        mtu: 67,
        ..NetConfig::default()
    };
    assert!(bad_mtu.validate().is_err());

    let bad_q = NetConfig {
        queue_size: 3,
        ..NetConfig::default()
    };
    assert!(bad_q.validate().is_err());

    let cfg = NetConfig {
        mac: [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee],
        mtu: 1420,
        queue_size: 64,
    };
    let mut dev = Net::new(backend, cfg).expect("Net::new");
    let mut raw = [0u8; 16];
    dev.read_config(0, &mut raw);
    assert_eq!(&raw[0..6], &cfg.mac);
    assert_eq!(u16::from_le_bytes([raw[6], raw[7]]), VIRTIO_NET_S_LINK_UP);
    assert_eq!(u16::from_le_bytes([raw[8], raw[9]]), 1);
    assert_eq!(u16::from_le_bytes([raw[10], raw[11]]), 1420);
    assert_eq!(&raw[12..16], &[0; 4]);

    // Writes to config space are ignored.
    dev.write_config(0, &[0xff; 12]);
    let mut after = [0u8; 12];
    dev.read_config(0, &mut after);
    assert_eq!(&after[0..6], &cfg.mac);
}

#[test]
fn arp_and_ndp_shim_and_dad_suppression() {
    let mem = test_mem();
    let (_port, backend) = ShmNicBackend::pair().expect("pair");
    let cfg = NetConfig {
        mac: [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
        mtu: 1500,
        queue_size: Q_SIZE,
    };
    let dev = Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net::new");
    let (mut t, irq) = setup_transport(dev, &mem);

    let mut rx_avail = 0u16;
    let mut rx_used = 0u16;
    let mut tx_avail = 0u16;
    let mut tx_used = 0u16;

    // Post 2 RX buffers
    let rx0 = BUF_BASE;
    let rx1 = BUF_BASE + 2048;
    write_desc(&mem, RX_DESC, 0, rx0, 2048, VIRTQ_DESC_F_WRITE, 0);
    write_desc(&mem, RX_DESC, 1, rx1, 2048, VIRTQ_DESC_F_WRITE, 0);
    post_avail(&mem, RX_AVAIL, &mut rx_avail, 0);
    post_avail(&mem, RX_AVAIL, &mut rx_avail, 1);

    // 1. Send ARP Request for 100.64.0.1 from 100.64.0.2
    let mut arp_tx = vec![0u8; VIRTIO_NET_HDR_LEN + ARP_FRAME_LEN];
    arp_tx[12..18].copy_from_slice(&[0xff; 6]);
    arp_tx[18..24].copy_from_slice(&cfg.mac);
    arp_tx[24..26].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
    arp_tx[26..28].copy_from_slice(&1u16.to_be_bytes());
    arp_tx[28..30].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
    arp_tx[30] = 6;
    arp_tx[31] = 4;
    arp_tx[32..34].copy_from_slice(&ARP_OPER_REQUEST.to_be_bytes());
    arp_tx[34..40].copy_from_slice(&cfg.mac);
    arp_tx[40..44].copy_from_slice(&[100, 64, 0, 2]);
    arp_tx[50..54].copy_from_slice(&[100, 64, 0, 1]);

    let tx0 = BUF_BASE + 8192;
    mem.write(GuestAddress(tx0), &arp_tx).expect("write arp tx");
    write_desc(&mem, TX_DESC, 0, tx0, arp_tx.len() as u32, 0, 0);
    post_avail(&mem, TX_AVAIL, &mut tx_avail, 0);
    write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);

    assert_eq!(pop_used(&mem, TX_USED, &mut tx_used), Some((0, 0)));
    let (rx_head, rx_len) = pop_used(&mem, RX_USED, &mut rx_used).expect("ARP reply");
    assert_eq!(rx_head, 0);
    assert_eq!(rx_len as usize, VIRTIO_NET_HDR_LEN + ARP_FRAME_LEN);
    let mut reply = vec![0u8; rx_len as usize];
    mem.read(GuestAddress(rx0), &mut reply).expect("read reply");
    assert_eq!(&reply[0..12], &[0u8; 12]);
    assert_eq!(&reply[12..18], &cfg.mac);
    assert_eq!(&reply[18..24], &GATEWAY_MAC);
    assert_eq!(&reply[24..26], &ETHERTYPE_ARP.to_be_bytes());
    assert_eq!(&reply[32..34], &ARP_OPER_REPLY.to_be_bytes());
    assert_eq!(&reply[34..40], &GATEWAY_MAC);
    assert_eq!(&reply[40..44], &[100, 64, 0, 1]);
    assert_eq!(&reply[44..50], &cfg.mac);
    assert_eq!(&reply[50..54], &[100, 64, 0, 2]);

    // 2. Send IPv6 DAD NS (src_ip == ::) -> MUST NOT reply!
    let target_ip = Ipv6Addr::new(0xfd00, 0x7276, 0x0002, 0, 0, 0, 0, 0x0053);
    let mut dad_ns = vec![0u8; VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + IPV6_HDR_LEN + 24];
    dad_ns[18..24].copy_from_slice(&cfg.mac);
    dad_ns[24..26].copy_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
    dad_ns[26] = 0x60;
    dad_ns[30..32].copy_from_slice(&24u16.to_be_bytes());
    dad_ns[32] = IPPROTO_ICMPV6;
    dad_ns[33] = 255;
    // src_ip = :: (already zero)
    dad_ns[50..66].copy_from_slice(&Ipv6Addr::new(0xff02, 0, 0, 0, 0, 1, 0xff00, 0x53).octets());
    dad_ns[66] = ICMPV6_TYPE_NS;
    dad_ns[74..90].copy_from_slice(&target_ip.octets());

    mem.write(GuestAddress(tx0), &dad_ns).expect("write dad ns");
    write_desc(&mem, TX_DESC, 1, tx0, dad_ns.len() as u32, 0, 0);
    post_avail(&mem, TX_AVAIL, &mut tx_avail, 1);
    write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
    assert_eq!(pop_used(&mem, TX_USED, &mut tx_used), Some((1, 0)));
    assert_eq!(pop_used(&mem, RX_USED, &mut rx_used), None);

    // 3. Send non-DAD IPv6 NS -> MUST receive valid ICMPv6 NA with verified checksum
    let guest_ip = Ipv6Addr::new(0xfd00, 0x7276, 0, 0, 0, 0, 0, 0x000a);
    let mut ns = dad_ns.clone();
    ns[34..50].copy_from_slice(&guest_ip.octets());
    mem.write(GuestAddress(tx0), &ns).expect("write ns");
    write_desc(&mem, TX_DESC, 2, tx0, ns.len() as u32, 0, 0);
    post_avail(&mem, TX_AVAIL, &mut tx_avail, 2);
    write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
    assert_eq!(pop_used(&mem, TX_USED, &mut tx_used), Some((2, 0)));

    let (na_head, na_len) = pop_used(&mem, RX_USED, &mut rx_used).expect("NDP NA reply");
    assert_eq!(na_head, 1);
    assert_eq!(
        na_len as usize,
        VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + IPV6_HDR_LEN + ICMPV6_NA_LEN
    );
    let mut na = vec![0u8; na_len as usize];
    mem.read(GuestAddress(rx1), &mut na).expect("read na");
    assert_eq!(&na[12..18], &cfg.mac);
    assert_eq!(&na[18..24], &GATEWAY_MAC);
    assert_eq!(&na[24..26], &ETHERTYPE_IPV6.to_be_bytes());
    let v6 = &na[26..66];
    assert_eq!(v6[7], 255);
    assert_eq!(&v6[8..24], &target_ip.octets());
    assert_eq!(&v6[24..40], &guest_ip.octets());
    let icmp = &na[66..];
    assert_eq!(icmp[0], ICMPV6_TYPE_NA);
    assert_eq!(icmp[1], 0);
    assert_eq!(
        u32::from_be_bytes([icmp[4], icmp[5], icmp[6], icmp[7]]),
        ICMPV6_NA_FLAGS_RSO
    );
    assert_eq!(&icmp[8..24], &target_ip.octets());
    assert_eq!(&icmp[24..26], &[ICMPV6_OPT_TARGET_LLA, 1]);
    assert_eq!(&icmp[26..32], &GATEWAY_MAC);
    // Checksum over packet including checksum field must fold to 0xffff (so !sum == 0).
    assert_eq!(icmpv6_checksum(&v6[8..24], &v6[24..40], icmp), 0);
}

#[test]
fn switch_dns_and_sandbox_to_sandbox_roundtrip() {
    let (sw, aliases) = make_switch();
    let (port_a, backend_a) = ShmNicBackend::pair().expect("pair A");
    let (port_b, backend_b) = ShmNicBackend::pair().expect("pair B");

    let ip_a = register_port(&sw, 1, port_a);
    let ip_b = register_port(&sw, 2, port_b);
    aliases.set_alias(
        1,
        0,
        42,
        "peer-b",
        JobId {
            shard: 0,
            sequence: 2,
        },
    );

    let mem_a = test_mem();
    let mem_b = test_mem();
    let cfg_a = NetConfig {
        mac: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a],
        mtu: 1500,
        queue_size: Q_SIZE,
    };
    let cfg_b = NetConfig {
        mac: [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b],
        mtu: 1500,
        queue_size: Q_SIZE,
    };
    let (mut ta, irqa) = setup_transport(
        Net::new(Box::new(backend_a) as Box<dyn NetBackend>, cfg_a).expect("Net A"),
        &mem_a,
    );
    let (mut tb, irqb) = setup_transport(
        Net::new(Box::new(backend_b) as Box<dyn NetBackend>, cfg_b).expect("Net B"),
        &mem_b,
    );

    let mut rx_avail_a = 0u16;
    let mut rx_used_a = 0u16;
    let mut tx_avail_a = 0u16;
    let mut tx_used_a = 0u16;
    let mut rx_avail_b = 0u16;
    let mut rx_used_b = 0u16;

    // Post RX buffers on both A and B.
    write_desc(&mem_a, RX_DESC, 0, BUF_BASE, 2048, VIRTQ_DESC_F_WRITE, 0);
    post_avail(&mem_a, RX_AVAIL, &mut rx_avail_a, 0);
    write_desc(&mem_b, RX_DESC, 0, BUF_BASE, 2048, VIRTQ_DESC_F_WRITE, 0);
    post_avail(&mem_b, RX_AVAIL, &mut rx_avail_b, 0);

    // 1. Guest A sends IPv6 UDP DNS query for peer-b.rvisor.internal to Switch DNS proxy.
    let dns_query = build_dns_query(0x1234, "peer-b.rvisor.internal", DNS_TYPE_AAAA);
    let dns_ip = AddressConfig::default().dns_ipv6;
    let v6_dns = build_ipv6_udp_packet(ip_a, dns_ip, 53000, 53, &dns_query);

    let mut tx_frame = Vec::with_capacity(VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + v6_dns.len());
    tx_frame.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
    tx_frame.extend_from_slice(&GATEWAY_MAC);
    tx_frame.extend_from_slice(&cfg_a.mac);
    tx_frame.extend_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
    tx_frame.extend_from_slice(&v6_dns);

    let tx_buf = BUF_BASE + 8192;
    mem_a
        .write(GuestAddress(tx_buf), &tx_frame)
        .expect("write tx");
    write_desc(&mem_a, TX_DESC, 0, tx_buf, tx_frame.len() as u32, 0, 0);
    post_avail(&mem_a, TX_AVAIL, &mut tx_avail_a, 0);
    write_u32(
        &mut ta,
        &mem_a,
        &irqa,
        REG_QUEUE_NOTIFY,
        NET_TX_QUEUE as u32,
    );
    assert_eq!(pop_used(&mem_a, TX_USED, &mut tx_used_a), Some((0, 0)));

    // Switch processes DNS query and pushes reply to port_a's RX ring.
    assert!(sw.poll_once() > 0);
    ta.host_event(&mem_a, &irqa);

    let (head, len) = pop_used(&mem_a, RX_USED, &mut rx_used_a).expect("DNS reply");
    assert_eq!(head, 0);
    let mut rx_bytes = vec![0u8; len as usize];
    mem_a
        .read(GuestAddress(BUF_BASE), &mut rx_bytes)
        .expect("read rx");
    assert_eq!(&rx_bytes[12..18], &cfg_a.mac);
    assert_eq!(&rx_bytes[18..24], &GATEWAY_MAC);
    assert_eq!(&rx_bytes[24..26], &ETHERTYPE_IPV6.to_be_bytes());
    let parsed = parse_ip_packet(&rx_bytes[26..]).expect("parse DNS reply IPv6");
    assert_eq!(parsed.src_ip, IpAddr::V6(dns_ip));
    assert_eq!(parsed.dst_ip, IpAddr::V6(ip_a));
    // Reply payload contains ip_b's 16-byte AAAA record.
    assert!(rx_bytes[26..].windows(16).any(|w| w == ip_b.octets()));

    // 2. Guest A sends IPv6 UDP packet directly to Guest B through the Switch.
    let payload = b"hello-vivid-switch";
    let v6_msg = build_ipv6_udp_packet(ip_a, ip_b, 40000, 40001, payload);
    tx_frame.clear();
    tx_frame.extend_from_slice(&[0u8; VIRTIO_NET_HDR_LEN]);
    tx_frame.extend_from_slice(&GATEWAY_MAC);
    tx_frame.extend_from_slice(&cfg_a.mac);
    tx_frame.extend_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
    tx_frame.extend_from_slice(&v6_msg);

    mem_a
        .write(GuestAddress(tx_buf), &tx_frame)
        .expect("write tx2");
    write_desc(&mem_a, TX_DESC, 1, tx_buf, tx_frame.len() as u32, 0, 0);
    post_avail(&mem_a, TX_AVAIL, &mut tx_avail_a, 1);
    write_u32(
        &mut ta,
        &mem_a,
        &irqa,
        REG_QUEUE_NOTIFY,
        NET_TX_QUEUE as u32,
    );
    assert_eq!(pop_used(&mem_a, TX_USED, &mut tx_used_a), Some((1, 0)));

    assert!(sw.poll_once() > 0);
    tb.host_event(&mem_b, &irqb);

    let (head_b, len_b) = pop_used(&mem_b, RX_USED, &mut rx_used_b).expect("Guest B RX");
    assert_eq!(head_b, 0);
    let mut rx_b = vec![0u8; len_b as usize];
    mem_b
        .read(GuestAddress(BUF_BASE), &mut rx_b)
        .expect("read rx_b");
    assert_eq!(&rx_b[12..18], &cfg_b.mac);
    assert_eq!(&rx_b[18..24], &GATEWAY_MAC);
    let parsed_b = parse_ip_packet(&rx_b[26..]).expect("parse B IPv6");
    assert_eq!(parsed_b.src_ip, IpAddr::V6(ip_a));
    assert_eq!(parsed_b.dst_ip, IpAddr::V6(ip_b));
    assert!(rx_b[26..].ends_with(payload));
}

#[test]
fn hostile_guest_inputs_and_oversized_rx_and_reset() {
    let mem = test_mem();
    let (port, backend) = ShmNicBackend::pair().expect("pair");
    let cfg = NetConfig {
        queue_size: Q_SIZE,
        ..NetConfig::default()
    };
    let (mut t, irq) = setup_transport(
        Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net"),
        &mem,
    );

    let mut rx_avail = 0u16;
    let mut rx_used = 0u16;
    let mut tx_avail = 0u16;
    let mut tx_used = 0u16;

    // Short TX frame (< 26 bytes) is dropped cleanly and returned to used ring.
    let tx_buf = BUF_BASE + 4096;
    mem.write(GuestAddress(tx_buf), &[0u8; 10])
        .expect("write short tx");
    write_desc(&mem, TX_DESC, 0, tx_buf, 10, 0, 0);
    post_avail(&mem, TX_AVAIL, &mut tx_avail, 0);
    write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
    assert!(t.is_active());
    assert_eq!(pop_used(&mem, TX_USED, &mut tx_used), Some((0, 0)));

    // Undersized RX buffer drops oversized frame cleanly without leaking descriptor or faulting.
    let mut ip_pkt = vec![0u8; 100];
    ip_pkt[0] = 0x45; // IPv4
    port.try_send(&NicFrame::new_ip(ip_pkt))
        .expect("enqueue rx");
    write_desc(&mem, RX_DESC, 0, BUF_BASE, 32, VIRTQ_DESC_F_WRITE, 0);
    post_avail(&mem, RX_AVAIL, &mut rx_avail, 0);
    t.host_event(&mem, &irq);
    assert!(t.is_active());
    assert_eq!(pop_used(&mem, RX_USED, &mut rx_used), Some((0, 0)));

    // Writable descriptor on TX queue faults the device -> STATUS_DEVICE_NEEDS_RESET.
    write_desc(&mem, TX_DESC, 1, tx_buf, 64, VIRTQ_DESC_F_WRITE, 0);
    post_avail(&mem, TX_AVAIL, &mut tx_avail, 1);
    write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
    assert!(!t.is_active());
    assert_ne!(read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET, 0);

    // Reset clears STATUS_DEVICE_NEEDS_RESET and internal state.
    write_u32(&mut t, &mem, &irq, REG_STATUS, 0);
    assert_eq!(read_u32(&mut t, REG_STATUS), 0);

    // Check config space still readable after reset.
    let mut mac = [0u8; 6];
    t.read(REG_CONFIG, &mut mac);
    assert_eq!(mac, cfg.mac);
}

#[test]
fn readable_descriptor_on_rx_faults_device() {
    let mem = test_mem();
    let (port, backend) = ShmNicBackend::pair().expect("pair");
    let cfg = NetConfig {
        queue_size: Q_SIZE,
        ..NetConfig::default()
    };
    let (mut t, irq) = setup_transport(
        Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net"),
        &mem,
    );

    let mut rx_avail = 0u16;
    let mut ip_pkt = vec![0u8; 40];
    ip_pkt[0] = 0x45;
    port.try_send(&NicFrame::new_ip(ip_pkt))
        .expect("enqueue rx");
    // Readable descriptor (flags = 0) on RX queue must fault the device.
    write_desc(&mem, RX_DESC, 0, BUF_BASE, 256, 0, 0);
    post_avail(&mem, RX_AVAIL, &mut rx_avail, 0);
    t.host_event(&mem, &irq);
    assert!(!t.is_active());
    assert_ne!(read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET, 0);
}

#[test]
fn rx_frame_preserved_when_avail_idx_rolls_back_before_pop() {
    struct RollbackOnceBackend {
        mem: Arc<GuestMemory>,
        rx_packets: VecDeque<Vec<u8>>,
        recv_calls: Arc<AtomicUsize>,
        rolled_back: bool,
    }

    impl NetBackend for RollbackOnceBackend {
        fn send_l3(&mut self, _ip_packet: &[u8]) -> io::Result<bool> {
            Ok(true)
        }

        fn recv_l3(&mut self, out: &mut Vec<u8>) -> io::Result<bool> {
            self.recv_calls.fetch_add(1, Ordering::AcqRel);
            let Some(pkt) = self.rx_packets.pop_front() else {
                return Ok(false);
            };
            out.extend_from_slice(&pkt);
            if !self.rolled_back {
                self.rolled_back = true;
                // Simulate a racy/hostile guest rolling back avail.idx between
                // `Queue::has_available` and `Queue::pop`.
                self.mem
                    .store_u16(GuestAddress(RX_AVAIL + 2), 0, Ordering::Release)
                    .expect("rollback avail.idx");
            }
            Ok(true)
        }
    }

    let mem = Arc::new(test_mem());
    let recv_calls = Arc::new(AtomicUsize::new(0));
    let mut ip_pkt = vec![0u8; 40];
    ip_pkt[0] = 0x45;
    ip_pkt[20..28].copy_from_slice(b"preserve");

    let backend = RollbackOnceBackend {
        mem: Arc::clone(&mem),
        rx_packets: VecDeque::from([ip_pkt.clone()]),
        recv_calls: Arc::clone(&recv_calls),
        rolled_back: false,
    };
    let cfg = NetConfig {
        queue_size: Q_SIZE,
        ..NetConfig::default()
    };
    let (mut t, irq) = setup_transport(
        Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net"),
        &mem,
    );

    let mut rx_avail = 0u16;
    let mut rx_used = 0u16;
    write_desc(&mem, RX_DESC, 0, BUF_BASE, 2048, VIRTQ_DESC_F_WRITE, 0);
    post_avail(&mem, RX_AVAIL, &mut rx_avail, 0);

    // First host_event pops the packet from backend, then avail.idx rolls back to 0 so `q.pop`
    // returns `Ok(None)`. The frame must remain stashed rather than being dropped.
    t.host_event(&mem, &irq);
    assert!(t.is_active());
    assert_eq!(recv_calls.load(Ordering::Acquire), 1);
    assert_eq!(pop_used(&mem, RX_USED, &mut rx_used), None);

    // Guest re-publishes avail.idx = 1. `arm_host_wakeup` must report pending work immediately,
    // and the next `host_event` must deliver the stashed frame without calling `recv_l3` again.
    mem.store_u16(GuestAddress(RX_AVAIL + 2), 1, Ordering::Release)
        .expect("restore avail.idx");
    assert_eq!(t.arm_host_wakeup(&mem), Ok(true));
    t.host_event(&mem, &irq);
    assert!(t.is_active());
    assert_eq!(recv_calls.load(Ordering::Acquire), 1);

    let (head, len) = pop_used(&mem, RX_USED, &mut rx_used).expect("stashed RX frame");
    assert_eq!(head, 0);
    assert_eq!(
        len as usize,
        VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + ip_pkt.len()
    );
    let mut rx_buf = vec![0u8; len as usize];
    mem.read(GuestAddress(BUF_BASE), &mut rx_buf)
        .expect("read stashed RX frame");
    assert_eq!(
        &rx_buf[VIRTIO_NET_HDR_LEN + ETH_HDR_LEN..],
        ip_pkt.as_slice()
    );
}

#[test]
fn backend_would_block_is_ignored_and_fatal_io_error_faults_device() {
    struct FaultyBackend {
        send_err: Option<io::ErrorKind>,
        recv_err: Option<io::ErrorKind>,
    }

    impl NetBackend for FaultyBackend {
        fn send_l3(&mut self, _ip_packet: &[u8]) -> io::Result<bool> {
            match self.send_err {
                Some(kind) => Err(io::Error::from(kind)),
                None => Ok(true),
            }
        }

        fn recv_l3(&mut self, _out: &mut Vec<u8>) -> io::Result<bool> {
            match self.recv_err {
                Some(kind) => Err(io::Error::from(kind)),
                None => Ok(false),
            }
        }
    }

    let make_ipv4_tx = |mac: [u8; 6]| {
        let mut frame = vec![0u8; VIRTIO_NET_HDR_LEN + ETH_HDR_LEN + 20];
        frame[12..18].copy_from_slice(&GATEWAY_MAC);
        frame[18..24].copy_from_slice(&mac);
        frame[24..26].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        frame[26] = 0x45;
        frame
    };

    let cfg = NetConfig {
        queue_size: Q_SIZE,
        ..NetConfig::default()
    };

    // 1. WouldBlock on both send_l3 and recv_l3 keeps the device active.
    let mem = test_mem();
    let backend = FaultyBackend {
        send_err: Some(io::ErrorKind::WouldBlock),
        recv_err: Some(io::ErrorKind::WouldBlock),
    };
    let (mut t, irq) = setup_transport(
        Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net"),
        &mem,
    );
    let mut rx_avail = 0u16;
    let mut rx_used = 0u16;
    let mut tx_avail = 0u16;
    let mut tx_used = 0u16;

    write_desc(&mem, RX_DESC, 0, BUF_BASE, 2048, VIRTQ_DESC_F_WRITE, 0);
    post_avail(&mem, RX_AVAIL, &mut rx_avail, 0);
    let tx_frame = make_ipv4_tx(cfg.mac);
    let tx_buf = BUF_BASE + 4096;
    mem.write(GuestAddress(tx_buf), &tx_frame)
        .expect("write tx");
    write_desc(&mem, TX_DESC, 0, tx_buf, tx_frame.len() as u32, 0, 0);
    post_avail(&mem, TX_AVAIL, &mut tx_avail, 0);

    write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
    t.host_event(&mem, &irq);
    assert!(t.is_active());
    assert_eq!(pop_used(&mem, TX_USED, &mut tx_used), Some((0, 0)));
    assert_eq!(pop_used(&mem, RX_USED, &mut rx_used), None);

    // 2. Fatal I/O error on send_l3 transitions the device to STATUS_DEVICE_NEEDS_RESET.
    let mem = test_mem();
    let backend = FaultyBackend {
        send_err: Some(io::ErrorKind::BrokenPipe),
        recv_err: None,
    };
    let (mut t, irq) = setup_transport(
        Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net"),
        &mem,
    );
    let mut tx_avail = 0u16;
    mem.write(GuestAddress(tx_buf), &tx_frame)
        .expect("write tx");
    write_desc(&mem, TX_DESC, 0, tx_buf, tx_frame.len() as u32, 0, 0);
    post_avail(&mem, TX_AVAIL, &mut tx_avail, 0);
    write_u32(&mut t, &mem, &irq, REG_QUEUE_NOTIFY, NET_TX_QUEUE as u32);
    assert!(!t.is_active());
    assert_ne!(read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET, 0);

    // 3. Fatal I/O error on recv_l3 transitions the device to STATUS_DEVICE_NEEDS_RESET.
    let mem = test_mem();
    let backend = FaultyBackend {
        send_err: None,
        recv_err: Some(io::ErrorKind::BrokenPipe),
    };
    let (mut t, irq) = setup_transport(
        Net::new(Box::new(backend) as Box<dyn NetBackend>, cfg).expect("Net"),
        &mem,
    );
    let mut rx_avail = 0u16;
    write_desc(&mem, RX_DESC, 0, BUF_BASE, 2048, VIRTQ_DESC_F_WRITE, 0);
    post_avail(&mem, RX_AVAIL, &mut rx_avail, 0);
    t.host_event(&mem, &irq);
    assert!(!t.is_active());
    assert_ne!(read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET, 0);
}
