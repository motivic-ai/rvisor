use super::*;
use crate::fleet_cloud::ManualClock;

#[test]
fn ceil_mul_bps_handles_rounding_and_zeroes() {
    assert_eq!(ceil_mul_bps(0, 10_000), 0);
    assert_eq!(ceil_mul_bps(10, 0), 0);
    assert_eq!(ceil_mul_bps(10, 5_000), 5);
    assert_eq!(ceil_mul_bps(3, 5_000), 2);
    assert_eq!(ceil_mul_bps(1, 1), 1);
    assert_eq!(ceil_mul_bps(10, 12_000), 12);
    assert_eq!(ceil_mul_bps(1, 12_000), 2);
}

#[test]
fn untracked_region_defaults_to_healthy_and_allows_provisioning() {
    let clock = Arc::new(ManualClock::new(1_000));
    let scaler = RegionBlackoutScaler::new(RegionScalingPolicy::default(), clock);
    assert_eq!(scaler.region_state("us-east-1"), RegionState::Healthy);
    assert_eq!(scaler.region_epoch("us-east-1"), None);
    assert!(scaler.is_provisioning_allowed("us-east-1"));
}

#[test]
fn apply_record_and_membership_event_share_epoch_fencing() {
    let clock = Arc::new(ManualClock::new(5_000));
    let mut scaler = RegionBlackoutScaler::new(RegionScalingPolicy::default(), clock.clone());

    let t1 = scaler.apply_record(&RegionStatusRecord {
        region_id: "us-west-2".into(),
        state: RegionState::Degraded,
        epoch: 2,
        updated_at_unix_ms: 4_500,
        reason: "snapshot sync".into(),
    });
    assert_eq!(
        t1,
        RegionScalerTransition::Applied {
            region: "us-west-2".into(),
            previous: RegionState::Healthy,
            current: RegionState::Degraded,
            epoch: 2,
        }
    );
    assert_eq!(
        scaler
            .region_entry("us-west-2")
            .unwrap()
            .observed_at_unix_ms,
        5_000
    );

    clock.advance_ms(250);
    let t2 =
        scaler.apply_membership_event(&MembershipEvent::RegionStatusChanged(RegionStatusEvent {
            region_id: "us-west-2".into(),
            previous_state: Some(RegionState::Degraded),
            state: RegionState::Blackout,
            epoch: 3,
            updated_at_unix_ms: 5_200,
            reason: "outage".into(),
        }));
    assert_eq!(
        t2,
        Some(RegionScalerTransition::Applied {
            region: "us-west-2".into(),
            previous: RegionState::Degraded,
            current: RegionState::Blackout,
            epoch: 3,
        })
    );
    assert!(!scaler.is_provisioning_allowed("us-west-2"));
    assert_eq!(
        scaler
            .region_entry("us-west-2")
            .unwrap()
            .observed_at_unix_ms,
        5_250
    );
}
