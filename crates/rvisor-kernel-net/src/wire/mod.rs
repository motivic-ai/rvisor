//! Wire-format L3/L4 packet codecs, fast 64-bit word-folded RFC 1071 checksums,
//! RFC 1624 incremental checksum updates, IPv4 fragment reassembly, and the virtual
//! NIC frame metadata (`NicFrameMeta`) / zero-copy [`TxFrameSink`] seam.

pub mod checksum;
pub mod icmp;
pub mod ip;
pub mod nic;
pub mod tcp;
pub mod udp;

pub use checksum::{
    ChecksumAccum, icmpv4_checksum, icmpv6_checksum, ipv4_header_checksum, rfc1624_update_u16,
    rfc1624_update_u32, rfc1624_update_udp_u16, rfc1624_update_udp_u32, tcp_checksum,
    transport_checksum, udp_checksum,
};
pub use icmp::{
    ICMP_HDR_LEN, ICMPV4_CODE_FRAG_NEEDED, ICMPV4_CODE_HOST_UNREACH, ICMPV4_CODE_NET_UNREACH,
    ICMPV4_CODE_PORT_UNREACH, ICMPV4_CODE_PROTO_UNREACH, ICMPV4_DEST_UNREACH, ICMPV4_ECHO_REPLY,
    ICMPV4_ECHO_REQUEST, ICMPV4_TIME_EXCEEDED, ICMPV6_CODE_ADDR_UNREACH, ICMPV6_CODE_NO_ROUTE,
    ICMPV6_CODE_PORT_UNREACH, ICMPV6_DEST_UNREACH, ICMPV6_ECHO_REPLY, ICMPV6_ECHO_REQUEST,
    ICMPV6_PACKET_TOO_BIG, ICMPV6_TIME_EXCEEDED, IcmpErrorKind, ParsedIcmpPacket, QuotedFlow,
    build_icmp_echo_vec, build_icmp_port_unreach_vec, build_icmp_ptb_vec, icmp_packet_len,
    parse_icmp_from_ip, parse_ip_icmp, parse_quoted_flow, write_ip_icmp_into,
};
pub use ip::{
    IP_PROTO_ICMP, IP_PROTO_ICMPV6, IP_PROTO_TCP, IP_PROTO_UDP, IPV4_FLAG_DF, IPV4_FLAG_MF,
    IPV4_FRAG_OFFSET_MASK, IPV4_HDR_LEN, IPV6_HDR_LEN, IpAddrBytes, Ipv4Reassembler,
    ParsedIpPacket, flow_hash_from_frame, flow_hash_from_tuple, parse_ip_packet, parse_ipv4,
    parse_ipv6, write_ipv4_header, write_ipv6_header,
};
pub use nic::{
    CapturedFrame, ChecksumMode, NIC_DEFAULT_CAPACITY, NIC_DEFAULT_MAX_MSG_LEN,
    NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS, NIC_FLAG_EGRESS, NIC_FLAG_GSO,
    NIC_FLAG_RX_CSUM, NIC_FLAG_TX_CSUM, NIC_FRAME_META_LEN, NIC_FRAME_META_VERSION,
    NIC_MAX_GSO_PAYLOAD_LEN, NicDevice, NicFrameMeta, SlabTxSink, TxFrameSink, VecTxSink,
};
pub use tcp::{
    ParsedTcpSegment, TCP_ACK, TCP_CWR, TCP_ECE, TCP_FIN, TCP_MAX_OPT_LEN, TCP_MIN_HDR_LEN,
    TCP_PSH, TCP_RST, TCP_SYN, TCP_URG, TcpOptions, TcpTxParams, build_ip_tcp_vec, parse_ip_tcp,
    parse_tcp_from_ip, tcp_packet_len, write_ip_tcp_from_extents, write_ip_tcp_into,
};
pub use udp::{
    ParsedUdpDatagram, UDP_HDR_LEN, build_ip_udp_vec, parse_ip_udp, parse_udp_from_ip,
    udp_packet_len, write_ip_udp_into,
};
