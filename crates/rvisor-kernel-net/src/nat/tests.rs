use super::*;
use crate::wire::icmp::{build_icmp_ptb_vec, parse_ip_icmp};
use crate::wire::ip::IpAddrBytes;
use crate::wire::nic::ChecksumMode;
use crate::wire::tcp::{TCP_SYN, TcpOptions, TcpTxParams, build_ip_tcp_vec, parse_ip_tcp};

#[test]
fn nat_tcp_and_icmp_quoted_error_incremental_checksums_valid() {
    let mut nat = NatTable::default();
    let blk = EgressPortBlock::new(1, Ipv4Addr::new(198, 51, 100, 10), 4096, 64);
    nat.add_egress_block(blk);

    let local = IpAddrBytes::from_v4(DEFAULT_LOCAL_IPV4);
    let remote = IpAddrBytes::v4(93, 184, 216, 34);
    let opts = TcpOptions::default();
    let params = TcpTxParams {
        src_ip: &local,
        dst_ip: &remote,
        src_port: 50000,
        dst_port: 443,
        seq: 1000,
        ack: 0,
        flags: TCP_SYN,
        window: 65535,
        ipv4_id: 7,
        ttl: 64,
        dscp_ecn: 0,
        options: &opts,
        csum: ChecksumMode::Software,
    };
    let mut out_pkt = build_ip_tcp_vec(&params, &[]);
    let mut meta = NicFrameMeta::new(0, 0, out_pkt.len() as u32);
    let res = nat.translate_outbound(&mut out_pkt, &mut meta, 1_000);
    let NatOutcome::Translated {
        region_id,
        public_ip,
        mapped_port,
    } = res
    else {
        panic!("expected translated, got {res:?}");
    };
    assert_eq!(region_id, 1);
    assert_eq!(public_ip, Ipv4Addr::new(198, 51, 100, 10));
    assert_eq!(mapped_port, 4096);

    // Verify RFC 1624 updated IPv4 + TCP checksums pass full software verification!
    let parsed_out = parse_ip_tcp(&out_pkt, ChecksumMode::Software)
        .expect("NAT outbound packet must have valid IPv4 & TCP checksums");
    assert_eq!(parsed_out.src_ip, IpAddrBytes::from_v4(public_ip));
    assert_eq!(parsed_out.src_port, 4096);

    // Simulate router sending ICMP Fragmentation Needed quoting `out_pkt` back to `public_ip`!
    let router = IpAddrBytes::v4(203, 0, 113, 1);
    let pub_bytes = IpAddrBytes::from_v4(public_ip);
    let mut icmp_err =
        build_icmp_ptb_vec(&router, &pub_bytes, 1280, &out_pkt, ChecksumMode::Software);
    let in_meta = NicFrameMeta::new(0, 0, icmp_err.len() as u32);
    let in_res = nat.translate_inbound(&mut icmp_err, &in_meta, 2_000);
    assert!(matches!(in_res, NatOutcome::Translated { .. }));

    // Verify outer IPv4 & outer ICMP checksums AND inner quoted src IP/port!
    let parsed_icmp = parse_ip_icmp(&icmp_err, ChecksumMode::Software)
        .expect("NAT inbound ICMP error must have valid IPv4 & ICMP checksums");
    assert_eq!(parsed_icmp.dst_ip, local);
    let (kind, quoted) = parsed_icmp.parse_error().expect("quoted flow");
    assert_eq!(
        kind,
        crate::wire::icmp::IcmpErrorKind::PacketTooBig { mtu: 1280 }
    );
    assert_eq!(quoted.inner_src_ip, local);
    assert_eq!(quoted.inner_src_port, 50000);
    assert_eq!(quoted.inner_dst_ip, remote);
    assert_eq!(quoted.inner_dst_port, 443);
}
