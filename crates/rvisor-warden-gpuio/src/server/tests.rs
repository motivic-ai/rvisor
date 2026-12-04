use std::time::{Duration, Instant};

use crate::protocol::{BrokerFd, IoctlResult};

use super::shared::{STALE_SPAWN_FAILS_AFTER, WorkerHub};
use super::*;

#[test]
fn a_claim_from_a_revoked_ring_is_refused_after_activation() {
    let workers = WorkerHub::new(1);
    let old = workers.activate(1).unwrap();
    let client = Arc::clone(&old);
    let deadline = Instant::now() + Duration::from_secs(10);
    let submitter = thread::spawn(move || {
        client.submit_and_wait_while(IoctlJobRequest::plain(BrokerFd(1), 1, 0, 0), || {
            Instant::now() < deadline
        })
    });
    let claim = loop {
        if let Some(claim) = old.try_claim() {
            break claim;
        }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    };
    assert!(workers.fence(false).is_empty());
    let new = workers.activate(2).unwrap();
    assert!(workers.start_ring_ioctl(&new).is_some());
    let result = workers
        .start_ring_ioctl(&old)
        .map(|_| IoctlResult { ret: 0 })
        .ok_or(BrokerError::NotActive);
    claim.complete(result);
    assert_eq!(submitter.join().unwrap(), Err(BrokerError::NotActive));
}

#[test]
fn a_fenced_job_whose_reply_thread_cannot_start_ends_its_connection() {
    let mut config = BrokerConfig::new("unused");
    config.arena_base = 0x0000_3300_0000_0000;
    let shared = Arc::new(BrokerShared::new(config, Arc::new(RealIoctlExecutor)).unwrap());
    let (mut blue_peer, blue) = UnixStream::pair().unwrap();
    let blue = Arc::new(blue);
    let held_by_a_worker = Arc::new(ReplyWriter {
        stream: Mutex::new(Some(Arc::clone(&blue))),
        within: shared.config.reply_send_timeout,
    });
    {
        let mut roles = shared.roles.lock().unwrap();
        roles.streams.insert(ConnId(1), blue);
        shared.activate(&mut roles, ConnId(1)).unwrap();
        roles.standby = Some(ConnId(2));
    }
    shared
        .workers
        .enqueue_uds_job(UdsIoctlJob {
            epoch: 1,
            req: IoctlJobRequest::plain(BrokerFd(1), 1, 0, 0),
            correlation_id: 7,
            writer: Arc::clone(&held_by_a_worker),
        })
        .unwrap();

    let blue_handler_ends = Arc::clone(&shared);
    STALE_SPAWN_FAILS_AFTER.set(Some(Box::new(move || {
        blue_handler_ends.detach_connection(ConnId(1))
    })));
    let (reply, _ring) = shared.commit_active(ConnId(2), None).unwrap();
    assert_eq!(reply.epoch, 2);

    blue_peer
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    assert_eq!(io::Read::read(&mut blue_peer, &mut [0u8; 1]).unwrap(), 0);
    drop(held_by_a_worker);
}
