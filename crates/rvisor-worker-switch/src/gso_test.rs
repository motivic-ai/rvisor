use super::*;
use crate::address::{
    AddressConfig, build_ipv4_tcp_packet, build_ipv6_tcp_packet, parse_ip_packet,
    verify_ipv4_header_checksum, verify_tcp_checksum,
};
use rvisor_protocol::JobId;
use std::net::Ipv4Addr;

#[test]
fn gso_ipv4_64k_segments_and_gro_coalesces_with_valid_checksums() {
    let payload: Vec<u8> = (0..65_536usize).map(|i| (i % 251) as u8).collect();
    let pkt = build_ipv4_tcp_packet(
        Ipv4Addr::new(198, 51, 100, 10),
        Ipv4Addr::new(203, 0, 113, 20),
        40000,
        443,
        10_000,
        50_000,
        tcp_flags::ACK | tcp_flags::PSH | tcp_flags::CWR | tcp_flags::FIN,
        65535,
        &payload,
    );
    let frame = NicFrame::new_gso_tcp(pkt, 1460, false);
    let segs = segment_tcp_gso(&frame);
    // ceil(65536 / 1460) = 45 segments (44 * 1460 + 1296)
    assert_eq!(segs.len(), 45);

    let mut reassembled = Vec::new();
    let mut expected_seq = 10_000u32;
    for (i, seg) in segs.iter().enumerate() {
        assert!(verify_ipv4_header_checksum(seg), "bad IPv4 csum on seg {i}");
        assert!(verify_tcp_checksum(seg), "bad TCP csum on seg {i}");
        let parsed = parse_ip_packet(seg).unwrap();
        let TransportMeta::Tcp {
            seq,
            flags,
            payload_offset,
            payload_len,
            ..
        } = parsed.transport
        else {
            panic!("expected TCP");
        };
        assert_eq!(seq, expected_seq);
        expected_seq = expected_seq.wrapping_add(payload_len as u32);
        if i == 0 {
            assert_ne!(flags & tcp_flags::CWR, 0, "CWR must be set on first seg");
        } else {
            assert_eq!(flags & tcp_flags::CWR, 0, "CWR must be cleared on seg {i}");
        }
        if i + 1 < segs.len() {
            assert_eq!(
                flags & (tcp_flags::PSH | tcp_flags::FIN),
                0,
                "PSH/FIN must only appear on final segment"
            );
            assert_eq!(payload_len, 1460);
        } else {
            assert_ne!(flags & tcp_flags::PSH, 0);
            assert_ne!(flags & tcp_flags::FIN, 0);
            assert_eq!(payload_len, 1296);
        }
        reassembled.extend_from_slice(&seg[payload_offset..payload_offset + payload_len]);
    }
    assert_eq!(reassembled, payload);

    // Now GRO coalesce them back!
    let mut gro = GroTable::default();
    let mut rx_frames = Vec::new();
    for seg in segs {
        gro.push(seg, NicFrameFlags::NORMAL, &mut rx_frames);
    }
    gro.flush_all(&mut rx_frames);

    // 44 * 1460 + 40 = 64280 <= 65535 -> 1st coalesced frame has 44 segments,
    // 45th segment (1296B) fits in 64280 + 1296 = 65576 > 65535 -> 2nd frame!
    assert_eq!(rx_frames.len(), 2);
    assert!(
        rx_frames[0]
            .header
            .flags
            .contains(NicFrameFlags::GRO_COALESCED)
    );
    let mut gro_bytes = Vec::new();
    for f in &rx_frames {
        assert!(verify_ipv4_header_checksum(&f.payload));
        assert!(verify_tcp_checksum(&f.payload));
        let p = parse_ip_packet(&f.payload).unwrap();
        let TransportMeta::Tcp {
            payload_offset,
            payload_len,
            ..
        } = p.transport
        else {
            panic!("expected TCP");
        };
        gro_bytes.extend_from_slice(&f.payload[payload_offset..payload_offset + payload_len]);
    }
    assert_eq!(gro_bytes, payload);
}

#[test]
fn gso_ipv6_and_single_frame_gro_coalescing() {
    let cfg = AddressConfig::default();
    let src = cfg.sandbox_ipv6(JobId::new(1, 10));
    let dst = cfg.sandbox_ipv6(JobId::new(1, 20));
    let payload: Vec<u8> = (0..32_768usize).map(|i| (i % 199) as u8).collect();
    let pkt = build_ipv6_tcp_packet(
        src,
        dst,
        5000,
        8080,
        100,
        200,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        &payload,
    );
    let frame = NicFrame::new_gso_tcp(pkt, 1440, true);
    let segs = segment_tcp_gso(&frame);
    assert_eq!(segs.len(), 23); // 22 * 1440 + 1088 = 32768
    for seg in &segs {
        assert!(verify_tcp_checksum(seg));
    }

    let mut gro = GroTable::default();
    let mut rx_frames = Vec::new();
    for seg in segs {
        gro.push(seg, NicFrameFlags::NORMAL, &mut rx_frames);
    }
    gro.flush_all(&mut rx_frames);

    // Entire 32 KiB coalesces into ONE single GRO frame!
    assert_eq!(rx_frames.len(), 1);
    assert!(
        rx_frames[0]
            .header
            .flags
            .contains(NicFrameFlags::GRO_COALESCED)
    );
    assert!(verify_tcp_checksum(&rx_frames[0].payload));
    let parsed = parse_ip_packet(&rx_frames[0].payload).unwrap();
    let TransportMeta::Tcp {
        flags,
        payload_offset,
        payload_len,
        ..
    } = parsed.transport
    else {
        panic!("expected TCP");
    };
    assert_ne!(flags & tcp_flags::PSH, 0);
    assert_eq!(payload_len, payload.len());
    assert_eq!(
        &rx_frames[0].payload[payload_offset..payload_offset + payload_len],
        payload.as_slice()
    );
}

#[test]
fn gso_mss_zero_and_oversized_mss_handling() {
    let payload = vec![0x42u8; 3000];
    let pkt = build_ipv4_tcp_packet(
        Ipv4Addr::new(198, 51, 100, 10),
        Ipv4Addr::new(203, 0, 113, 20),
        12345,
        443,
        1000,
        2000,
        tcp_flags::ACK | tcp_flags::PSH | tcp_flags::CWR | tcp_flags::FIN,
        65535,
        &payload,
    );

    // gso_mss == 0 and is_gso == false => passthrough as 1 segment without splitting.
    let segs_no_gso = segment_tcp_packet(&pkt, 0, false, false);
    assert_eq!(segs_no_gso.len(), 1);
    assert_eq!(segs_no_gso[0], pkt);

    // gso_mss == 0 with is_gso == true => falls back to DEFAULT_IPV4_MSS (1460).
    let segs_default_mss = segment_tcp_packet(&pkt, 0, true, false);
    assert_eq!(segs_default_mss.len(), 3); // 1460 + 1460 + 80
    for (i, seg) in segs_default_mss.iter().enumerate() {
        assert!(verify_ipv4_header_checksum(seg));
        assert!(verify_tcp_checksum(seg));
        let parsed = parse_ip_packet(seg).unwrap();
        let TransportMeta::Tcp { flags, .. } = parsed.transport else {
            panic!("expected TCP");
        };
        if i == 0 {
            assert_ne!(flags & tcp_flags::CWR, 0);
            assert_eq!(flags & (tcp_flags::PSH | tcp_flags::FIN), 0);
        } else if i + 1 == segs_default_mss.len() {
            assert_eq!(flags & tcp_flags::CWR, 0);
            assert_ne!(flags & tcp_flags::PSH, 0);
            assert_ne!(flags & tcp_flags::FIN, 0);
        } else {
            assert_eq!(
                flags & (tcp_flags::CWR | tcp_flags::PSH | tcp_flags::FIN),
                0
            );
        }
    }

    // Oversized MSS (>= payload_len) emits a single finalized segment.
    let segs_oversized = segment_tcp_packet(&pkt, 9000, true, true);
    assert_eq!(segs_oversized.len(), 1);
    assert!(verify_ipv4_header_checksum(&segs_oversized[0]));
    assert!(verify_tcp_checksum(&segs_oversized[0]));
}

#[test]
fn gso_non_tcp_and_control_packet_passthrough() {
    use crate::address::build_ipv4_udp_packet;

    // Non-TCP (UDP) packet passes through untouched.
    let udp = build_ipv4_udp_packet(
        Ipv4Addr::new(10, 0, 0, 1),
        Ipv4Addr::new(10, 0, 0, 2),
        5000,
        53,
        &[0xAA; 2000],
    );
    let segs_udp = segment_tcp_packet(&udp, 1000, true, true);
    assert_eq!(segs_udp.len(), 1);
    assert_eq!(segs_udp[0], udp);

    // Malformed / non-IP bytes pass through untouched.
    let garbage = vec![0x00, 0x11, 0x22, 0x33];
    assert_eq!(
        segment_tcp_packet(&garbage, 1460, true, true),
        vec![garbage]
    );

    // SYN and RST TCP packets are never segmented even if payload > mss.
    for ctrl_flag in [tcp_flags::SYN, tcp_flags::RST] {
        let ctrl_pkt = build_ipv4_tcp_packet(
            Ipv4Addr::new(10, 0, 0, 1),
            Ipv4Addr::new(10, 0, 0, 2),
            40000,
            80,
            100,
            0,
            ctrl_flag,
            65535,
            &[0x55; 2000],
        );
        let segs = segment_tcp_packet(&ctrl_pkt, 500, true, true);
        assert_eq!(segs.len(), 1);
        assert!(verify_ipv4_header_checksum(&segs[0]));
        assert!(verify_tcp_checksum(&segs[0]));
    }
}

#[test]
fn gro_flushes_on_out_of_order_seq_and_control_flags() {
    let src = Ipv4Addr::new(198, 51, 100, 1);
    let dst = Ipv4Addr::new(203, 0, 113, 2);
    let mut gro = GroTable::default();
    let mut out = Vec::new();

    // Segment 1: seq 1000..2000 (buffered, not flushed yet).
    let s1 = build_ipv4_tcp_packet(
        src,
        dst,
        40000,
        443,
        1000,
        500,
        tcp_flags::ACK,
        65535,
        &[1u8; 1000],
    );
    gro.push(s1, NicFrameFlags::NORMAL, &mut out);
    assert!(out.is_empty());
    assert_eq!(gro.pending_flows(), 1);

    // Out-of-order segment: seq 3000..4000 must flush s1 first, then buffer s3.
    let s3_ooo = build_ipv4_tcp_packet(
        src,
        dst,
        40000,
        443,
        3000,
        500,
        tcp_flags::ACK,
        65535,
        &[3u8; 1000],
    );
    gro.push(s3_ooo, NicFrameFlags::NORMAL, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(gro.pending_flows(), 1);

    // Control packet (RST) flushes buffered s3_ooo and emits RST immediately.
    let rst = build_ipv4_tcp_packet(src, dst, 40000, 443, 4000, 500, tcp_flags::RST, 65535, &[]);
    gro.push(rst, NicFrameFlags::NORMAL, &mut out);
    assert_eq!(out.len(), 3);
    assert_eq!(gro.pending_flows(), 0);

    // SYN packet also flushes any buffered flow and emits immediately.
    let s4 = build_ipv4_tcp_packet(
        src,
        dst,
        40001,
        443,
        100,
        0,
        tcp_flags::ACK,
        65535,
        &[4u8; 500],
    );
    gro.push(s4, NicFrameFlags::NORMAL, &mut out);
    assert_eq!(gro.pending_flows(), 1);
    let syn = build_ipv4_tcp_packet(src, dst, 40001, 443, 600, 0, tcp_flags::SYN, 65535, &[]);
    gro.push(syn, NicFrameFlags::NORMAL, &mut out);
    assert_eq!(out.len(), 5);
    assert_eq!(gro.pending_flows(), 0);

    // FIN on an in-order follow-up coalesces and immediately flushes the bucket.
    let d1 = build_ipv4_tcp_packet(
        src,
        dst,
        40002,
        443,
        1000,
        1,
        tcp_flags::ACK,
        65535,
        &[0xAA; 1000],
    );
    let d2_fin = build_ipv4_tcp_packet(
        src,
        dst,
        40002,
        443,
        2000,
        1,
        tcp_flags::ACK | tcp_flags::FIN,
        65535,
        &[0xBB; 1000],
    );
    let before = out.len();
    gro.push(d1, NicFrameFlags::NORMAL, &mut out);
    assert_eq!(out.len(), before);
    gro.push(d2_fin, NicFrameFlags::NORMAL, &mut out);
    assert_eq!(out.len(), before + 1);
    assert_eq!(gro.pending_flows(), 0);
    let flushed = parse_ip_packet(&out[before].payload).unwrap();
    let TransportMeta::Tcp {
        flags, payload_len, ..
    } = flushed.transport
    else {
        panic!("expected TCP");
    };
    assert_ne!(flags & tcp_flags::FIN, 0);
    assert_eq!(payload_len, 2000);
}
