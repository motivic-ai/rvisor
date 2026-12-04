use super::*;

fn ymdhm(year: i64, month: u8, day: u8, hour: u8, minute: u8) -> u64 {
    utc_to_unix_sec(year, month, day, hour, minute).expect("valid UTC timestamp")
}

#[test]
fn utc_calendar_roundtrip_and_leap_years() {
    let cases = [
        (1970, 1, 1, 0, 0, 4u8),  // Thursday
        (1970, 1, 4, 0, 0, 0u8),  // Sunday
        (2000, 2, 29, 12, 30, 2), // Leap year divisible by 400 (Tuesday)
        (2024, 2, 29, 23, 59, 4), // Leap year (Thursday)
        (2100, 3, 1, 0, 0, 1),    // 2100 is NOT a leap year (Monday)
        (2026, 11, 29, 22, 15, 0),
    ];
    for (y, m, d, h, min, expected_dow) in cases {
        let ts = ymdhm(y, m, d, h, min);
        assert_eq!(unix_sec_to_utc(ts), (y, m, d, h, min, expected_dow));
        assert_eq!(day_of_week_utc(y, m, d), expected_dow);
    }
}

#[test]
fn parse_ranges_steps_lists_and_sunday_7() {
    let e1 = CronExpr::parse("*/15 0-6/2 1,15 1-12/3 7").expect("valid");
    assert!(e1.matches_minute(0));
    assert!(e1.matches_minute(15));
    assert!(e1.matches_minute(30));
    assert!(e1.matches_minute(45));
    assert!(!e1.matches_minute(1));
    assert!(e1.matches_hour(0));
    assert!(e1.matches_hour(2));
    assert!(e1.matches_hour(6));
    assert!(!e1.matches_hour(8));
    assert!(e1.matches_month(1));
    assert!(e1.matches_month(4));
    assert!(e1.matches_month(10));
    assert!(!e1.matches_month(2));

    // DOW 7 and DOW 0 are identical (Sunday).
    let sun0 = CronExpr::parse("0 0 * * 0").expect("sun 0");
    let sun7 = CronExpr::parse("0 0 * * 7").expect("sun 7");
    assert_eq!(sun0, sun7);

    // Range 5-7 covers Fri(5), Sat(6), Sun(0).
    let weekend = CronExpr::parse("0 9 * * 5-7").expect("fri-sun");
    assert!(weekend.matches_day(1, 5));
    assert!(weekend.matches_day(1, 6));
    assert!(weekend.matches_day(1, 0));
    assert!(!weekend.matches_day(1, 1));
}

#[test]
fn parse_rejects_invalid_syntax() {
    let bad = [
        "",
        "   ",
        "* * * *",
        "* * * * * *",
        "*/0 * * * *",
        "0 0 * * 1-5/0",
        "60 * * * *",
        "* 24 * * *",
        "* * 0 * *",
        "* * 32 * *",
        "* * * 0 *",
        "* * * 13 *",
        "* * * * 8",
        "10-5 * * * *",
        "5/2 * * * *",
        "1,,2 * * * *",
        ",1 * * * *",
        "1, * * * *",
        "abc * * * *",
        "0\t0 * * *",
        "0 0 * * *\n",
        "0 0 * * \x00",
    ];
    for expr in bad {
        assert!(
            CronExpr::parse(expr).is_err(),
            "expected `{expr:?}` to be rejected"
        );
    }
}

#[test]
fn next_firing_leap_year_feb_29() {
    let expr = CronExpr::parse("0 0 29 2 *").expect("feb 29");
    // From 2024-02-28 23:59 -> 2024-02-29 00:00
    let t1 = expr
        .next_firing_after(ymdhm(2024, 2, 28, 23, 59))
        .expect("2024");
    assert_eq!(t1, ymdhm(2024, 2, 29, 0, 0));

    // Strictly after 2024-02-29 00:00 -> 2028-02-29 00:00
    let t2 = expr.next_firing_after(t1).expect("2028");
    assert_eq!(t2, ymdhm(2028, 2, 29, 0, 0));

    // Across century non-leap year 2100: 2096-02-29 -> 2104-02-29
    let t3 = expr
        .next_firing_after(ymdhm(2096, 2, 29, 0, 0))
        .expect("2104");
    assert_eq!(t3, ymdhm(2104, 2, 29, 0, 0));

    // Impossible date (Feb 31) returns None without hanging.
    let impossible = CronExpr::parse("0 0 31 2 *").expect("syntactically valid");
    assert_eq!(impossible.next_firing_after(ymdhm(2024, 1, 1, 0, 0)), None);
}

#[test]
fn vixie_dom_and_dow_union_semantics() {
    // 15th of the month OR Monday (dow=1), at 00:00 UTC.
    // In Jan 2024: Jan 1 is Monday, Jan 8 is Monday, Jan 15 is Monday, Jan 22 is Monday.
    // In Feb 2024: Feb 15 is Thursday (dow=4), Feb 12 is Monday, Feb 19 is Monday.
    let expr = CronExpr::parse("0 0 15 * 1").expect("dom+dow");
    let after_feb10 = expr.next_firing_after(ymdhm(2024, 2, 10, 0, 0)).unwrap();
    assert_eq!(after_feb10, ymdhm(2024, 2, 12, 0, 0)); // Monday
    let after_feb12 = expr.next_firing_after(after_feb10).unwrap();
    assert_eq!(after_feb12, ymdhm(2024, 2, 15, 0, 0)); // 15th (Thursday)
    let after_feb15 = expr.next_firing_after(after_feb12).unwrap();
    assert_eq!(after_feb15, ymdhm(2024, 2, 19, 0, 0)); // Monday
}

#[test]
fn due_firings_all_four_flag_combinations_and_catchup_cap() {
    let store = CronTriggerStore::new();
    let base_sec = ymdhm(2025, 1, 1, 0, 0);
    let base_ms = base_sec * 1000;

    let combos = [
        ("alo-t-cer-f", true, false),
        ("alo-t-cer-t", true, true),
        ("alo-f-cer-f", false, false),
        ("alo-f-cer-t", false, true),
    ];

    for (name, at_least_once, cancel_existing_run) in combos {
        let rec = store
            .create_at(
                10,
                CronTriggerSpec {
                    name: name.to_owned(),
                    expr: "*/5 * * * *".to_owned(),
                    target_function: Some("worker-fn".to_owned()),
                    target_image: None,
                    spec_digest: None,
                    at_least_once,
                    cancel_existing_run,
                    enabled: true,
                },
                base_ms,
            )
            .expect("create");
        assert_eq!(rec.at_least_once, at_least_once);
        assert_eq!(rec.cancel_existing_run, cancel_existing_run);
    }

    // Advance 20 minutes: slots at +5, +10, +15, +20 (4 slots).
    let now_sec = base_sec + 20 * 60;
    let planned = store.plan_due_firings(now_sec);

    let by_name =
        |n: &str| -> Vec<&PlannedCronFiring> { planned.iter().filter(|p| p.name == n).collect() };

    // at_least_once = true -> all 4 slots.
    for (name, cancel) in [("alo-t-cer-f", false), ("alo-t-cer-t", true)] {
        let items = by_name(name);
        assert_eq!(items.len(), 4, "{name}");
        let expected_ts = [
            base_sec + 5 * 60,
            base_sec + 10 * 60,
            base_sec + 15 * 60,
            base_sec + 20 * 60,
        ];
        for (item, &ts) in items.iter().zip(&expected_ts) {
            assert_eq!(item.scheduled_unix_sec, ts);
            assert_eq!(item.cancel_existing_run, cancel);
            assert_eq!(
                item.firing_request_id,
                deterministic_cron_firing_id(item.schedule_id, ts)
            );
        }
    }

    // at_least_once = false -> only the single most recent slot (+20m).
    for (name, cancel) in [("alo-f-cer-f", false), ("alo-f-cer-t", true)] {
        let items = by_name(name);
        assert_eq!(items.len(), 1, "{name}");
        assert_eq!(items[0].scheduled_unix_sec, base_sec + 20 * 60);
        assert_eq!(items[0].cancel_existing_run, cancel);
        assert_eq!(
            items[0].firing_request_id,
            deterministic_cron_firing_id(items[0].schedule_id, base_sec + 20 * 60)
        );
    }

    // Second call at same timestamp yields nothing (state advanced atomically).
    assert!(store.plan_due_firings(now_sec).is_empty());

    // Catchup cap prevents OOM on a multi-year jump.
    let every_min = CronExpr::parse("* * * * *").unwrap();
    let huge_jump = every_min.due_firings(base_sec, base_sec + 10 * 365 * 86_400, true);
    assert_eq!(huge_jump.len(), MAX_CATCHUP_FIRINGS);
    assert_eq!(huge_jump[0], base_sec + 60);

    // at_least_once = false over a 10-year jump returns only the single latest slot in O(1).
    let latest_only = every_min.due_firings(base_sec, base_sec + 10 * 365 * 86_400 + 37, false);
    assert_eq!(latest_only, vec![base_sec + 10 * 365 * 86_400]);
}

fn spec(name: &str, expr: &str, at_least_once: bool) -> CronTriggerSpec {
    CronTriggerSpec {
        name: name.to_owned(),
        expr: expr.to_owned(),
        target_function: Some("fn".to_owned()),
        target_image: None,
        spec_digest: None,
        at_least_once,
        cancel_existing_run: false,
        enabled: true,
    }
}

/// Reference matcher: evaluates one minute boundary directly from the fields.
fn naive_matches(expr: &CronExpr, ts: u64) -> bool {
    let (y, mo, d, h, mi, dow) = unix_sec_to_utc(ts);
    assert_eq!(dow, day_of_week_utc(y, mo, d));
    expr.matches_month(mo)
        && expr.matches_day(d, dow)
        && expr.matches_hour(h)
        && expr.matches_minute(mi)
}

#[test]
fn next_and_prev_agree_with_minute_by_minute_scan() {
    let exprs = [
        "* * * * *",
        "*/7 * * * *",
        "0 0 29 2 *",
        "0 0 29 2 1",
        "30 12 * * 0",
        "59 23 31 12 *",
        "0 0 */2 * 1",
        "0 0 1-31/2 * 1",
        "15 3,9,21 1,15,31 * 5-7",
        "0 0 28-31 2 *",
    ];
    // Windows straddling a leap day, a non-leap century, and a year boundary.
    let windows = [
        (ymdhm(2024, 2, 26, 0, 0), 5 * 24 * 60),
        (ymdhm(2100, 2, 26, 0, 0), 5 * 24 * 60),
        (ymdhm(2025, 12, 29, 0, 0), 5 * 24 * 60),
    ];
    for raw in exprs {
        let expr = CronExpr::parse(raw).expect(raw);
        for &(start, minutes) in &windows {
            let matches: Vec<u64> = (0..minutes)
                .map(|i| start + i * 60)
                .filter(|&ts| naive_matches(&expr, ts))
                .collect();
            // next_firing_after walks exactly the scanned matches.
            let mut cursor = start - 1;
            for &want in &matches {
                let got = expr.next_firing_after(cursor).expect("next");
                assert_eq!(got, want, "`{raw}` next after {cursor}");
                cursor = got;
            }
            // prev_firing_at_or_before walks them back, including mid-minute seconds.
            for &want in matches.iter().rev().take(50) {
                assert_eq!(expr.prev_firing_at_or_before(want), Some(want), "`{raw}`");
                assert_eq!(expr.prev_firing_at_or_before(want + 59), Some(want));
                let before = expr.prev_firing_at_or_before(want - 1);
                assert!(before.is_none_or(|b| b < want), "`{raw}`");
            }
        }
    }
}

#[test]
fn dom_dow_star_semantics_match_cronie() {
    // `*/2` in DOM counts as `*` (cronie DOM_STAR): odd days AND Monday.
    // January 2024 Mondays: 1, 8, 15, 22, 29 -> odd ones: 1, 15, 29.
    let and = CronExpr::parse("0 0 */2 * 1").unwrap();
    assert_eq!(
        and.next_firing_after(ymdhm(2024, 1, 1, 0, 0)),
        Some(ymdhm(2024, 1, 15, 0, 0))
    );
    // `1-31/2` is restricted: odd days OR Monday.
    let or = CronExpr::parse("0 0 1-31/2 * 1").unwrap();
    assert_eq!(
        or.next_firing_after(ymdhm(2024, 1, 1, 0, 0)),
        Some(ymdhm(2024, 1, 3, 0, 0))
    );
    assert_eq!(
        or.next_firing_after(ymdhm(2024, 1, 7, 0, 0)),
        Some(ymdhm(2024, 1, 8, 0, 0))
    );
    // DOW-only and DOM-only.
    let mondays = CronExpr::parse("0 0 * * 1").unwrap();
    assert_eq!(
        mondays.next_firing_after(ymdhm(2024, 1, 2, 0, 0)),
        Some(ymdhm(2024, 1, 8, 0, 0))
    );
    let fifteenth = CronExpr::parse("0 0 15 * *").unwrap();
    assert_eq!(
        fifteenth.next_firing_after(ymdhm(2024, 1, 15, 0, 0)),
        Some(ymdhm(2024, 2, 15, 0, 0))
    );
    // Leap day OR any Monday in February.
    let leap_or_monday = CronExpr::parse("0 0 29 2 1").unwrap();
    assert_eq!(
        leap_or_monday.next_firing_after(ymdhm(2024, 2, 26, 0, 0)),
        Some(ymdhm(2024, 2, 29, 0, 0))
    );
    assert_eq!(
        leap_or_monday.next_firing_after(ymdhm(2025, 2, 24, 0, 0)),
        Some(ymdhm(2026, 2, 2, 0, 0))
    );
}

#[test]
fn year_rollover_both_directions() {
    let expr = CronExpr::parse("59 23 31 12 *").unwrap();
    assert_eq!(
        expr.next_firing_after(ymdhm(2025, 6, 1, 0, 0)),
        Some(ymdhm(2025, 12, 31, 23, 59))
    );
    assert_eq!(
        expr.next_firing_after(ymdhm(2025, 12, 31, 23, 59)),
        Some(ymdhm(2026, 12, 31, 23, 59))
    );
    assert_eq!(
        expr.prev_firing_at_or_before(ymdhm(2026, 1, 1, 0, 0)),
        Some(ymdhm(2025, 12, 31, 23, 59))
    );
    let jan1 = CronExpr::parse("0 0 1 1 *").unwrap();
    assert_eq!(
        jan1.prev_firing_at_or_before(ymdhm(2025, 12, 31, 23, 59)),
        Some(ymdhm(2025, 1, 1, 0, 0))
    );
    // Nothing before the epoch.
    assert_eq!(jan1.prev_firing_at_or_before(0), Some(0));
    let feb = CronExpr::parse("0 0 1 2 *").unwrap();
    assert_eq!(feb.prev_firing_at_or_before(ymdhm(1970, 1, 15, 0, 0)), None);
    // No overflow near u64::MAX.
    assert_eq!(
        CronExpr::parse("* * * * *")
            .unwrap()
            .next_firing_after(u64::MAX),
        None
    );
}

#[test]
fn store_rejects_limits_and_never_firing_expressions() {
    let store = CronTriggerStore::new();
    let now_ms = ymdhm(2025, 1, 1, 0, 0) * 1000;

    for never in ["0 0 31 2 *", "0 0 30 2 *", "0 0 31 4,6,9,11 *"] {
        let err = store
            .create_at(1, spec("never", never, true), now_ms)
            .unwrap_err();
        assert!(
            matches!(err, CronError::InvalidInput(_)),
            "{never}: {err:?}"
        );
    }
    // Feb 29 is rare but real.
    store
        .create_at(1, spec("leap", "0 0 29 2 *", true), now_ms)
        .expect("feb 29 fires");
    // PATCH to a never-firing expression is refused and leaves the record intact.
    let err = store
        .update_at(
            1,
            "leap",
            CronTriggerPatch {
                expr: Some("0 0 31 2 *".to_owned()),
                ..CronTriggerPatch::default()
            },
            now_ms,
        )
        .unwrap_err();
    assert!(matches!(err, CronError::InvalidInput(_)));
    assert_eq!(store.get(1, "leap").unwrap().expr, "0 0 29 2 *");

    let long_expr = format!("0 0 * * *{}", " ".repeat(MAX_CRON_EXPR_LEN));
    assert!(CronExpr::parse(&long_expr).is_err());
    assert!(matches!(
        store.create_at(1, spec("padded", &long_expr, true), now_ms),
        Err(CronError::InvalidInput(_))
    ));
    let mut long_target = spec("long-target", "* * * * *", true);
    long_target.target_function = Some("f".repeat(MAX_CRON_TARGET_LEN + 1));
    assert!(matches!(
        store.create_at(1, long_target, now_ms),
        Err(CronError::InvalidInput(_))
    ));
    let mut long_name = spec("x", "* * * * *", true);
    long_name.name = "a".repeat(MAX_TRIGGER_NAME_LEN + 1);
    assert!(store.create_at(1, long_name, now_ms).is_err());
    assert!(
        store
            .create_at(0, spec("zero", "* * * * *", true), now_ms)
            .is_err()
    );

    // Per-tenant quota: tenant 2 fills up, tenant 3 is unaffected.
    for i in 0..MAX_CRON_TRIGGERS_PER_TENANT {
        store
            .create_at(2, spec(&format!("t{i}"), "0 * * * *", true), now_ms)
            .expect("under quota");
    }
    assert_eq!(
        store.create_at(2, spec("one-more", "0 * * * *", true), now_ms),
        Err(CronError::QuotaExceeded {
            tenant_id: 2,
            limit: MAX_CRON_TRIGGERS_PER_TENANT
        })
    );
    store
        .create_at(3, spec("one-more", "0 * * * *", true), now_ms)
        .expect("other tenant unaffected");
    assert!(store.delete(2, "t0"));
    store
        .create_at(2, spec("one-more", "0 * * * *", true), now_ms)
        .expect("room after delete");
}

#[test]
fn updates_never_replan_a_slot_already_planned() {
    let store = CronTriggerStore::new();
    let base = ymdhm(2025, 1, 1, 0, 0);
    store
        .create_at(7, spec("every-min", "* * * * *", true), base * 1000)
        .unwrap();

    // The planner's clock runs ahead of the API's: it plans 10 slots.
    let ahead = base + 10 * 60;
    assert_eq!(store.plan_due_firings(ahead).len(), 10);

    // An API-side PATCH stamped with an older clock changes the expression
    // and toggles enabled; none of that may rewind the cursor.
    for patch in [
        CronTriggerPatch {
            expr: Some("*/1 * * * *".to_owned()),
            ..CronTriggerPatch::default()
        },
        CronTriggerPatch {
            enabled: Some(false),
            ..CronTriggerPatch::default()
        },
        CronTriggerPatch {
            enabled: Some(true),
            ..CronTriggerPatch::default()
        },
    ] {
        let rec = store
            .update_at(7, "every-min", patch, (base + 60) * 1000)
            .unwrap();
        if rec.enabled {
            assert_eq!(rec.next_firing_unix_sec, Some(ahead + 60));
        }
    }
    assert!(store.plan_due_firings(ahead).is_empty());
    let next = store.plan_due_firings(ahead + 60);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].scheduled_unix_sec, ahead + 60);
}

#[test]
fn disabled_triggers_skip_missed_slots_on_reenable() {
    let store = CronTriggerStore::new();
    let base = ymdhm(2025, 1, 1, 0, 0);
    store
        .create_at(7, spec("five", "*/5 * * * *", true), base * 1000)
        .unwrap();
    let off = CronTriggerPatch {
        enabled: Some(false),
        ..CronTriggerPatch::default()
    };
    store.update_at(7, "five", off, base * 1000).unwrap();
    assert!(store.plan_due_firings(base + 3600).is_empty());

    let on = CronTriggerPatch {
        enabled: Some(true),
        ..CronTriggerPatch::default()
    };
    let rec = store
        .update_at(7, "five", on, (base + 3600) * 1000)
        .unwrap();
    assert_eq!(rec.next_firing_unix_sec, Some(base + 3600 + 300));
    let planned = store.plan_due_firings(base + 3600 + 600);
    let slots: Vec<u64> = planned.iter().map(|p| p.scheduled_unix_sec).collect();
    assert_eq!(slots, vec![base + 3600 + 300, base + 3600 + 600]);
    assert_eq!(
        store.get(7, "five").unwrap().last_fired_unix_sec,
        Some(base + 3600 + 600)
    );
}

#[test]
fn catchup_cap_resumes_without_gaps_or_duplicates() {
    let store = CronTriggerStore::new();
    let base = ymdhm(2025, 1, 1, 0, 0);
    store
        .create_at(7, spec("every-min", "* * * * *", true), base * 1000)
        .unwrap();
    let total = MAX_CATCHUP_FIRINGS as u64 * 2 + 17;
    let now = base + total * 60;
    let mut all = Vec::new();
    loop {
        let batch = store.plan_due_firings(now);
        if batch.is_empty() {
            break;
        }
        assert!(batch.len() <= MAX_CATCHUP_FIRINGS);
        all.extend(batch.into_iter().map(|p| p.scheduled_unix_sec));
    }
    let want: Vec<u64> = (1..=total).map(|i| base + i * 60).collect();
    assert_eq!(all, want);
}

#[test]
fn concurrent_planners_never_double_fire() {
    let store = CronTriggerStore::new();
    let base = ymdhm(2025, 1, 1, 0, 0);
    for (tid, name) in [(1, "a"), (1, "b"), (2, "a")] {
        store
            .create_at(tid, spec(name, "* * * * *", true), base * 1000)
            .unwrap();
    }
    let minutes = 240u64;
    let handles: Vec<_> = (0..8)
        .map(|t| {
            let store = store.clone();
            std::thread::spawn(move || {
                let mut out = Vec::new();
                for i in 0..=minutes {
                    // Interleaved, partly out-of-order clocks.
                    let m = if (i + t) % 3 == 0 {
                        i.saturating_sub(2)
                    } else {
                        i
                    };
                    out.extend(store.plan_due_firings(base + m * 60 + t));
                }
                out
            })
        })
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    for h in handles {
        for p in h.join().unwrap() {
            assert_eq!(
                p.firing_request_id,
                deterministic_cron_firing_id(p.schedule_id, p.scheduled_unix_sec)
            );
            assert!(
                seen.insert((p.schedule_id, p.scheduled_unix_sec)),
                "double fire of {p:?}"
            );
        }
    }
    // Drain whatever the last-clock thread did not reach, then check completeness.
    for p in store.plan_due_firings(base + minutes * 60 + 59) {
        assert!(seen.insert((p.schedule_id, p.scheduled_unix_sec)));
    }
    assert_eq!(seen.len(), 3 * minutes as usize);
}

#[test]
fn record_json_uses_opaque_cron_id_and_unix_ms_timestamps() {
    let store = CronTriggerStore::new();
    let base_sec = ymdhm(2025, 1, 1, 0, 0);
    let rec = store
        .create_at(1, spec("nightly", "*/5 * * * *", true), base_sec * 1000)
        .unwrap();
    let json = record_to_json(&rec, false);
    let obj = json.as_object().unwrap();
    assert!(!obj.contains_key("spec_digest"));
    let internal_json = record_to_json(&rec, true);
    assert!(
        internal_json
            .as_object()
            .unwrap()
            .contains_key("spec_digest")
    );
    let id = obj.get("id").and_then(JsonValue::as_str).unwrap();
    let sid = obj.get("schedule_id").and_then(JsonValue::as_str).unwrap();
    assert_eq!(id, sid);
    assert_eq!(
        rvisor_common::id::parse_opaque_id_u64(rvisor_common::id::ID_PREFIX_CRON, id).unwrap(),
        rec.schedule_id
    );
    assert_eq!(
        obj.get("next_firing_unix_ms").and_then(JsonValue::as_u64),
        rec.next_firing_unix_sec.map(|s| s * 1000)
    );
    assert!(obj.get("last_fired_unix_ms").unwrap().is_null());
    assert!(!obj.contains_key("next_firing_unix_sec"));
    assert!(!obj.contains_key("last_fired_unix_sec"));

    // Lookup, update, and delete by schedule_id work.
    assert_eq!(store.get_by_id(1, rec.schedule_id), Some(rec.clone()));
    assert!(store.get_by_id(2, rec.schedule_id).is_none());
    let updated = store
        .update_by_id(
            1,
            rec.schedule_id,
            CronTriggerPatch {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!updated.enabled);
    assert!(store.delete_by_id(1, rec.schedule_id));
    assert!(!store.delete_by_id(1, rec.schedule_id));
}
