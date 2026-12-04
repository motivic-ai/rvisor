use super::control_plane::next_request_id;
use super::report::percentile;

#[test]
fn percentile_is_nearest_rank() {
    let xs: Vec<f64> = (1..=100).map(f64::from).collect();
    assert_eq!(percentile(&xs, 50), 50.0);
    assert_eq!(percentile(&xs, 99), 99.0);
    assert_eq!(percentile(&xs, 7), 7.0);
    assert_eq!(percentile(&[3.0], 99), 3.0);
    assert!(percentile(&[], 50).is_nan());
}

#[test]
fn request_ids_are_unique_32_hex() {
    let a = next_request_id();
    let b = next_request_id();
    assert_eq!(a.len(), 32);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a, b);
}
