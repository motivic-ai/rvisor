use rvisor_blob::hash_data;

use super::*;

#[test]
fn slow_requests_use_default_spin_and_restore_policy() {
    let (mut ep, _peer) = RingPair::create(default_pager_ring_config()).unwrap();
    apply_client_spin_budget(&mut ep);

    let budget = (
        SpinPolicy::Duration(PAGER_CLIENT_SPIN_BUDGET),
        SpinPolicy::Duration(PAGER_CLIENT_SPIN_BUDGET),
    );
    let default_spin = (
        SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
        SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
    );
    let blob_id = hash_data(b"spin-policy-unit-test");

    let budgeted_reqs = [
        PagerRequest::Hello {
            min_version: MIN_PAGER_PROTO_VERSION,
            max_version: PAGER_PROTO_VERSION,
            job_id: JobId::new(1, 1),
        },
        PagerRequest::ResolveBlob {
            blob_id,
            offset: 0,
            len: 4096,
        },
        PagerRequest::QueryBlobPresence {
            blob_id,
            offset: 0,
            len: 4096,
        },
        PagerRequest::ResolveExternal {
            grant_id: 1,
            key: "k".into(),
            pin: ExternalPin::Etag("e".into()),
            offset: 0,
            len: 4096,
        },
        PagerRequest::UnpinBlob { blob_id },
        PagerRequest::RedeclarePins {
            blobs: vec![blob_id],
        },
        PagerRequest::Prefetch {
            targets: vec![PrefetchRange {
                blob_id,
                offset: 0,
                len: 4096,
            }],
        },
        PagerRequest::PeerServe {
            transfer_key: "t".into(),
            total_len: 4096,
        },
        PagerRequest::PeerRelease {
            transfer_key: "t".into(),
        },
    ];

    for req in &budgeted_reqs {
        let observed = with_call_spin_policy(&mut ep, req, |ep| {
            (ep.tx().spin_policy(), ep.rx().spin_policy())
        });
        assert_eq!(observed, budget, "expected budget during {req:?}");
        assert_eq!((ep.tx().spin_policy(), ep.rx().spin_policy()), budget);
    }

    let slow_reqs = [
        PagerRequest::PutMemfd {
            class: BlobClass::Data,
            offset: 0,
            len: 4096,
        },
        PagerRequest::PeerPull {
            transfer_key: "t".into(),
            src_offset: 0,
            dst_offset: 0,
            len: 4096,
        },
        PagerRequest::VolumeRelay {
            volume_id: 1,
            seq: 1,
            payload: vec![1, 2, 3],
        },
    ];

    for req in &slow_reqs {
        let observed = with_call_spin_policy(&mut ep, req, |ep| {
            (ep.tx().spin_policy(), ep.rx().spin_policy())
        });
        assert_eq!(
            observed, default_spin,
            "expected ring default spin during {req:?}"
        );
        assert_eq!(
            (ep.tx().spin_policy(), ep.rx().spin_policy()),
            budget,
            "expected budget restored after Ok {req:?}"
        );

        let res: Result<(), PagerError> = with_call_spin_policy(&mut ep, req, |ep| {
            assert_eq!((ep.tx().spin_policy(), ep.rx().spin_policy()), default_spin);
            Err(PagerError::Protocol("simulated error".into()))
        });
        assert!(res.is_err());
        assert_eq!(
            (ep.tx().spin_policy(), ep.rx().spin_policy()),
            budget,
            "expected budget restored after Err {req:?}"
        );
    }

    // Restores a caller-overridden policy (not hardcoded to PAGER_CLIENT_SPIN_BUDGET).
    let custom = SpinPolicy::Duration(Duration::from_micros(5));
    ep.tx_mut().set_spin_policy(custom);
    ep.rx_mut().set_spin_policy(custom);
    let err: Result<(), PagerError> = with_call_spin_policy(&mut ep, &slow_reqs[2], |ep| {
        assert_eq!((ep.tx().spin_policy(), ep.rx().spin_policy()), default_spin);
        Err(PagerError::Protocol("simulated error".into()))
    });
    assert!(err.is_err());
    assert_eq!(
        (ep.tx().spin_policy(), ep.rx().spin_policy()),
        (custom, custom)
    );
}
