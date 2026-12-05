use std::os::unix::net::UnixStream;
use std::sync::mpsc;

use rvisor_warden_control::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame, write_frame};

use super::super::tests::test_dir;
use super::*;

const LIVENESS: Duration = Duration::from_secs(30);

#[test]
fn a_write_that_cannot_finish_holds_up_only_its_own_clients_later_answers() {
    let dir = test_dir("answers");
    let server = WardenControlServer::bind(dir.path().join("control.sock")).unwrap();
    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        let queued = |client: u64| {
            lock_unpoison(&answers.lanes.0)
                .get(&client)
                .map(VecDeque::len)
        };
        let (wrote, written) = mpsc::channel();
        let (entered, in_write) = mpsc::channel();
        // Dropped when this closure unwinds, so a failed assertion below still lets the
        // scope join the writer.
        let (release, held) = mpsc::channel::<()>();
        let stalled = wrote.clone();
        answers.send(1, move |_| {
            entered.send(()).unwrap();
            let _ = held.recv_timeout(LIVENESS);
            let _ = stalled.send("stalled");
        });
        in_write.recv_timeout(LIVENESS).unwrap();

        // Client 1's writer is in a write and stays there. What the supervisor owes that
        // client meanwhile is queued behind it, and the supervisor is not held.
        let dest = Destination {
            client_id: 1,
            correlation_id: 7,
        };
        answers.refuse_snapshot(dest);
        answers.refuse_exec(dest);
        answers.fail_exec(dest, "machine ended");
        for later in ["second", "third"] {
            let wrote = wrote.clone();
            answers.send(1, move |_| {
                let _ = wrote.send(later);
            });
        }
        assert_eq!(queued(1), Some(5));

        let other = wrote.clone();
        answers.send(2, move |_| {
            let _ = other.send("another client");
        });
        assert_eq!(written.recv_timeout(LIVENESS), Ok("another client"));

        // The wait for answers ends at its bound, not when this client's are written.
        answers.flush(Duration::from_millis(20));
        assert_eq!(queued(1), Some(5));

        release.send(()).unwrap();
        for answer in ["stalled", "second", "third"] {
            assert_eq!(written.recv_timeout(LIVENESS), Ok(answer));
        }
        answers.flush(LIVENESS);
        assert_eq!(queued(1), None);

        answers.send(1, move |_| {
            let _ = wrote.send("after the lane emptied");
        });
        assert_eq!(written.recv_timeout(LIVENESS), Ok("after the lane emptied"));
    });
    server.shutdown();
}

#[test]
fn send_msg_to_disconnected_client_reports_client_id() {
    let dir = test_dir("answers-disconnect");
    let socket = dir.path().join("control.sock");
    let server = WardenControlServer::bind(&socket).unwrap();
    let mut client = UnixStream::connect(&socket).unwrap();
    client.set_read_timeout(Some(LIVENESS)).unwrap();
    write_frame(&mut client, 1, &Msg::QueryStatus).unwrap();
    assert!(matches!(
        read_frame(&mut client, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap(),
        Some((_, Msg::Status(_)))
    ));
    drop(client);

    // Wait briefly for server to observe EOF and remove client 1.
    let deadline = std::time::Instant::now() + LIVENESS;
    while server.connected_clients() > 0 && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }

    thread::scope(|scope| {
        let answers = Answers::new(scope, &server);
        answers.send_msg(
            Destination {
                client_id: 1,
                correlation_id: 9,
            },
            Msg::NotifyMaintenanceAck,
        );
        answers.flush(LIVENESS);
        assert_eq!(answers.try_recv_disconnected(), Some(1));
    });
    server.shutdown();
}
