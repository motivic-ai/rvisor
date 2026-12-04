use super::*;

#[test]
fn messages_that_name_a_worker_print_its_text_form() {
    let cases = [
        (
            MembershipError::StaleLeaseTerm {
                worker_id: 400,
                expected: LeaseTerm(3),
                actual: LeaseTerm(2),
            },
            "stale lease term for worker worker-00000000000cg: expected=3, actual=2",
        ),
        (
            MembershipError::WorkerNotFound(u64::MAX),
            "worker worker-fzzzzzzzzzzzz not found",
        ),
        (
            MembershipError::WorkerDeparted {
                worker_id: 400,
                lease_term: LeaseTerm(3),
                reason: DepartureReason::LeaseExpired,
            },
            "worker worker-00000000000cg (lease_term=3) has already departed (LeaseExpired)",
        ),
    ];
    for (err, text) in cases {
        assert_eq!(err.to_string(), text);
    }
}
