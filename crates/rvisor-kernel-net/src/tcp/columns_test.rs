use super::*;
use crate::buf::PAGE_SIZE;

#[test]
fn all_columns_are_power_of_two_and_round_trip() {
    for sz in [
        4,
        ConnTupleRow::SIZE,
        TcpHotRow::SIZE,
        SackCubicRackRow::SIZE,
        BufMetaRow::SIZE,
        TimersRow::SIZE,
        TcpOptsRow::SIZE,
        StatsRow::SIZE,
        EcnTelemetryV2Row::SIZE,
        RttNsV3Row::SIZE,
    ] {
        assert!(sz.is_power_of_two() && sz <= PAGE_SIZE);
    }

    let tuple = ConnTupleRow {
        ip_version: 6,
        snd_wscale: 7,
        rcv_wscale: 8,
        domain: 10,
        local_port: 8080,
        remote_port: 54321,
        local_mss: 1440,
        remote_mss: 1400,
        flags: TUPLE_FLAG_SACK_PERM | TUPLE_FLAG_TS_ENABLED,
        cc_algo: CongestionAlgo::Cubic as u8,
        ttl: 64,
        local_ip: [1; 16],
        remote_ip: [2; 16],
        sandbox_epoch: 42,
        listener_id: 9,
        iss: 0xdead_beef,
    };
    let mut b64 = [0u8; 64];
    tuple.encode(&mut b64);
    assert_eq!(ConnTupleRow::decode(&b64), tuple);

    let hot = TcpHotRow {
        state: TcpState::Established as u8,
        flags: HOT_FLAG_NEED_ACK,
        dup_acks: 2,
        ca_state: CaState::Recovery as u8,
        snd_una: 1000,
        snd_nxt: 5000,
        snd_wnd: 65536,
        snd_wl1: 2000,
        snd_wl2: 1000,
        rcv_nxt: 9000,
        rcv_wnd: 131072,
        ts_recent: 12345,
        last_ack_sent: 8000,
        cwnd: 14600,
        ssthresh: 65536,
        srtt_us: 25_000,
        rttvar_us: 5_000,
        rto_us: 200_000,
        ts_offset: 777,
    };
    hot.encode(&mut b64);
    assert_eq!(TcpHotRow::decode(&b64), hot);

    let warm = SackCubicRackRow {
        rcv_sack_blocks: [(100, 200), (300, 400), (0, 0), (0, 0)],
        snd_scoreboard: [(10, 20), (30, 40), (50, 60), (70, 80)],
        cubic_w_max: 100,
        cubic_w_last_max: 90,
        cubic_k_us: 500_000,
        cubic_origin_point: 100,
        cubic_ack_cnt: 7,
        recover_seq: 9999,
        cubic_epoch_start_us: 1_234_567,
        rack_xmit_ts_us: 9_876_543,
        rack_end_seq: 5555,
        rack_min_rtt_us: 10_000,
        rack_reo_wnd_us: 2_500,
        pmtu: 1500,
        rcv_sack_count: 2,
        snd_scoreboard_count: 4,
        rto_count: 1,
        warm_flags: WARM_FLAG_FAST_CONV | WARM_FLAG_REORDERED,
        plpmtu_probe_size: 1400,
        plpmtu_state: 1,
        plpmtu_probes: 2,
    };
    let mut b128 = [0u8; 128];
    warm.encode(&mut b128);
    assert_eq!(SackCubicRackRow::decode(&b128), warm);
}
