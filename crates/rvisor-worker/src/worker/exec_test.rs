use super::*;

#[test]
fn a_full_command_queue_is_busy_like_a_full_client_table() {
    assert_eq!(control_errno(error_codes::COMMAND_QUEUE_FULL), -16);
    assert_eq!(control_errno(error_codes::TOO_MANY_CLIENTS), -16);
    assert_eq!(control_errno(error_codes::INVALID_STATE), -3);
}
