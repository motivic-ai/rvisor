use super::*;

fn valid_policy(len: usize) -> Vec<u8> {
    assert!(len >= NET_POLICY_HEADER_LEN);
    let mut bytes = vec![0u8; len];
    bytes[0..4].copy_from_slice(&NET_POLICY_SPEC_MAGIC);
    bytes[4..6].copy_from_slice(&NET_POLICY_SPEC_VERSION.to_le_bytes());
    bytes
}

#[test]
fn validate_net_policy_header_enforces_size_magic_and_version() {
    assert!(validate_net_policy_header(&valid_policy(NET_POLICY_HEADER_LEN)).is_ok());
    assert!(validate_net_policy_header(&valid_policy(MAX_NET_POLICY_SPEC_BYTES)).is_ok());

    let too_long = valid_policy(MAX_NET_POLICY_SPEC_BYTES + 1);
    assert!(
        validate_net_policy_header(&too_long)
            .unwrap_err()
            .contains("exceeds maximum")
    );

    let too_short = valid_policy(NET_POLICY_HEADER_LEN)[..NET_POLICY_HEADER_LEN - 1].to_vec();
    assert!(
        validate_net_policy_header(&too_short)
            .unwrap_err()
            .contains("shorter than")
    );

    let mut bad_magic = valid_policy(NET_POLICY_HEADER_LEN);
    bad_magic[0..4].copy_from_slice(b"BAD!");
    assert!(
        validate_net_policy_header(&bad_magic)
            .unwrap_err()
            .contains("invalid magic")
    );

    for bad_ver in [0u16, 2u16, u16::MAX] {
        let mut bytes = valid_policy(NET_POLICY_HEADER_LEN);
        bytes[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        assert!(
            validate_net_policy_header(&bytes)
                .unwrap_err()
                .contains("unsupported `net_policy` version")
        );
    }
}
