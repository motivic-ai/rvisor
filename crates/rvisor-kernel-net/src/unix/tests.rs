use super::*;
use crate::abi::FdHandle;

#[test]
fn a_peek_takes_its_right_under_the_receivers_slot_lock_and_a_refused_one_stays_queued() {
    let table = UnixTable::new();
    let mut deferred = DeferredActions::new();
    let creds = PeerCredentials::new(1, 0, 0);
    let limit = RecvControlLimit { max_rights: 1 };
    let right = FdHandle::foreign(7, 3);

    for sock_type in [UnixSockType::Dgram, UnixSockType::Stream] {
        let (a, b) = table.socketpair(sock_type, creds).unwrap();
        let control = SendControl {
            rights: vec![right],
            creds: None,
        };
        table
            .sendmsg(
                a,
                b"pk",
                None,
                control,
                MsgFlags::EMPTY,
                creds,
                &mut deferred,
            )
            .unwrap();
        let slot = table.slot_arc(b.index).unwrap();
        let mut buf = [0u8; 4];

        let refused = table
            .recvmsg_taking_rights(b, &mut buf, MsgFlags::PEEK, limit, &mut deferred, |_, _| {
                false
            })
            .unwrap();
        assert!(refused.rights.is_empty(), "{sock_type:?}");
        assert!(refused.flags.contains(MsgFlags::CTRUNC), "{sock_type:?}");
        assert!(deferred.released_fds.is_empty(), "{sock_type:?}");

        for (flags, slot_locked) in [(MsgFlags::PEEK, true), (MsgFlags::EMPTY, false)] {
            let out = table
                .recvmsg_taking_rights(b, &mut buf, flags, limit, &mut deferred, |_, peek| {
                    assert_eq!(peek, slot_locked);
                    assert_eq!(slot.try_lock().is_err(), slot_locked, "{sock_type:?}");
                    true
                })
                .unwrap();
            assert_eq!(out.rights, vec![right], "{sock_type:?}");
            assert!(!out.flags.contains(MsgFlags::CTRUNC), "{sock_type:?}");
        }
        table.close(a, &mut deferred).unwrap();
        table.close(b, &mut deferred).unwrap();
    }
    assert_eq!(table.live_count(), 0);
}

#[test]
fn seqpacket_zero_byte_messages_capped_by_unix_max_dgram_qlen() {
    let table = UnixTable::new();
    let mut deferred = DeferredActions::new();
    let creds = PeerCredentials::new(1, 0, 0);
    let (a, b) = table.socketpair(UnixSockType::SeqPacket, creds).unwrap();

    for i in 0..UNIX_MAX_DGRAM_QLEN {
        let n = table
            .sendmsg(
                a,
                &[],
                None,
                SendControl::default(),
                MsgFlags::EMPTY,
                creds,
                &mut deferred,
            )
            .unwrap_or_else(|e| panic!("zero-byte seqpacket send #{i} failed: {e:?}"));
        assert_eq!(n, 0);
    }

    // The (UNIX_MAX_DGRAM_QLEN + 1)-th zero-byte message must fail with EAGAIN.
    let err = table
        .sendmsg(
            a,
            &[],
            None,
            SendControl::default(),
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap_err();
    assert_eq!(err, Errno::EAGAIN);
    assert!(
        !table.poll_readiness(a).unwrap().contains(Readiness::OUT),
        "full seqpacket peer queue must clear POLLOUT"
    );

    table.close(a, &mut deferred).unwrap();
    table.close(b, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);
}
