// Cron compatibility pins for issue #672.
//
// Every case goes through FORGE's own APIs: `forge::checker::schedule_checker`
// for `forge check`, and `forge::runtime::wake_service::next_fire` for the
// runtime. All instants are fixed UTC values; no wall clock is read.

use chrono::{DateTime, TimeZone, Utc};
use forge::ast::WhenExpr;
use forge::checker::schedule_checker;
use forge::parser::parse;
use forge::runtime::wake_service::next_fire;

fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, minute, second)
        .single()
        .expect("valid fixed UTC instant")
}

/// Run the expression through the schedule checker's `when: cron "..."` path.
/// A source that FORGE's parser itself rejects counts as rejected by `forge check`.
fn forge_check_accepts(expr: &str) -> bool {
    let src = format!(
        "agent a\n  schedule s\n    when: cron \"{expr}\"\n    mode: spawn\n    prompt: \"p\"\n  on start\n    say \"ok\"\n"
    );
    match parse(&src) {
        Ok(program) => !schedule_checker::check(&program, "test.forge")
            .iter()
            .any(|d| d.code == "E116"),
        Err(_) => false,
    }
}

/// Ask the runtime for the next three fire times strictly after each previous one.
fn runtime_next_three(expr: &str, from: DateTime<Utc>) -> Result<[DateTime<Utc>; 3], ()> {
    let mut cursor = from;
    let mut times = Vec::with_capacity(3);
    for _ in 0..3 {
        let next = next_fire(&WhenExpr::Cron(expr.to_string()), cursor).map_err(|_| ())?;
        times.push(next);
        cursor = next;
    }
    Ok([times[0], times[1], times[2]])
}

/// Assert the pinned result, and that `forge check` and the runtime agree:
/// either both accept (and the runtime produces the pinned three times), or
/// both reject (and no fire times exist).
fn assert_case(label: &str, expr: &str, from: DateTime<Utc>, expected: Option<[DateTime<Utc>; 3]>) {
    let check_accepts = forge_check_accepts(expr);
    let runtime = runtime_next_three(expr, from);
    match expected {
        Some(expected) => {
            assert!(
                check_accepts,
                "{label}: forge check rejected valid expression `{expr}`"
            );
            let actual = runtime
                .unwrap_or_else(|_| panic!("{label}: runtime rejected valid expression `{expr}`"));
            assert_eq!(actual, expected, "{label}: next fire times for `{expr}`");
        }
        None => {
            assert!(
                !check_accepts,
                "{label}: forge check accepted invalid expression `{expr}`"
            );
            assert!(
                runtime.is_err(),
                "{label}: runtime accepted invalid expression `{expr}`"
            );
        }
    }
}

fn assert_next_three(label: &str, expr: &str, from: DateTime<Utc>, expected: [DateTime<Utc>; 3]) {
    assert_case(label, expr, from, Some(expected));
}

fn assert_rejected(label: &str, expr: &str, from: DateTime<Utc>) {
    assert_case(label, expr, from, None);
}

#[test]
fn next_three_for_documented_cron_form() {
    assert_next_three(
        "docs example `0 9 * * *`",
        "0 9 * * *",
        utc(2026, 1, 1, 0, 0, 0),
        [
            utc(2026, 1, 1, 9, 0, 0),
            utc(2026, 1, 2, 9, 0, 0),
            utc(2026, 1, 3, 9, 0, 0),
        ],
    );
}

#[test]
fn next_three_for_lists_ranges_steps_and_range_steps() {
    let from = utc(2026, 1, 1, 0, 0, 0);

    assert_next_three(
        "weekday list",
        "0 9 * * 1,3,5",
        from,
        [
            utc(2026, 1, 2, 9, 0, 0),
            utc(2026, 1, 5, 9, 0, 0),
            utc(2026, 1, 7, 9, 0, 0),
        ],
    );
    assert_next_three(
        "hour range",
        "0 9-17 * * *",
        from,
        [
            utc(2026, 1, 1, 9, 0, 0),
            utc(2026, 1, 1, 10, 0, 0),
            utc(2026, 1, 1, 11, 0, 0),
        ],
    );
    assert_next_three(
        "minute step",
        "*/15 * * * *",
        from,
        [
            utc(2026, 1, 1, 0, 15, 0),
            utc(2026, 1, 1, 0, 30, 0),
            utc(2026, 1, 1, 0, 45, 0),
        ],
    );
    assert_next_three(
        "hour range with step",
        "0 9-17/2 * * *",
        from,
        [
            utc(2026, 1, 1, 9, 0, 0),
            utc(2026, 1, 1, 11, 0, 0),
            utc(2026, 1, 1, 13, 0, 0),
        ],
    );
}

#[test]
fn next_three_for_month_and_weekday_names_in_both_cases() {
    let from = utc(2026, 1, 1, 0, 0, 0);
    let expected = [
        utc(2026, 1, 1, 9, 0, 0),
        utc(2026, 1, 2, 9, 0, 0),
        utc(2026, 1, 5, 9, 0, 0),
    ];

    assert_next_three(
        "lowercase month and weekday names",
        "0 9 * jan-mar mon-fri",
        from,
        expected,
    );
    assert_next_three(
        "uppercase month and weekday names",
        "0 9 * JAN-MAR MON-FRI",
        from,
        expected,
    );
}

#[test]
fn sunday_is_accepted_as_both_0_and_7() {
    let from = utc(2026, 1, 1, 0, 0, 0);
    let expected = [
        utc(2026, 1, 4, 9, 0, 0),
        utc(2026, 1, 11, 9, 0, 0),
        utc(2026, 1, 18, 9, 0, 0),
    ];

    assert_next_three("Sunday as 0", "0 9 * * 0", from, expected);
    assert_next_three("Sunday as 7", "0 9 * * 7", from, expected);
}

#[test]
fn next_three_for_weekday_quarter_hours_during_workday() {
    assert_next_three(
        "*/15 9-17 * * 1-5",
        "*/15 9-17 * * 1-5",
        utc(2026, 1, 1, 0, 0, 0),
        [
            utc(2026, 1, 1, 9, 0, 0),
            utc(2026, 1, 1, 9, 15, 0),
            utc(2026, 1, 1, 9, 30, 0),
        ],
    );
}

#[test]
fn next_three_for_last_day_of_month() {
    assert_next_three(
        "last day of month `L`",
        "0 0 L * *",
        utc(2026, 1, 1, 0, 0, 0),
        [
            utc(2026, 1, 31, 0, 0, 0),
            utc(2026, 2, 28, 0, 0, 0),
            utc(2026, 3, 31, 0, 0, 0),
        ],
    );
}

#[test]
fn next_three_for_february_29() {
    assert_next_three(
        "29 February",
        "0 0 29 2 *",
        utc(2026, 1, 1, 0, 0, 0),
        [
            utc(2028, 2, 29, 0, 0, 0),
            utc(2032, 2, 29, 0, 0, 0),
            utc(2036, 2, 29, 0, 0, 0),
        ],
    );
}

#[test]
fn next_three_across_year_rollover() {
    assert_next_three(
        "year rollover",
        "0 9 * * *",
        utc(2026, 12, 31, 23, 0, 0),
        [
            utc(2027, 1, 1, 9, 0, 0),
            utc(2027, 1, 2, 9, 0, 0),
            utc(2027, 1, 3, 9, 0, 0),
        ],
    );
}

#[test]
fn dom_and_dow_both_set_behaves_as_either_not_both() {
    // 2026-01-01 is a Thursday. `0 0 13 * 5` fires on Fridays and on the 13th.
    // If it required both, the first fire would be a Friday the 13th instead.
    assert_next_three(
        "DOM OR DOW (either, not both)",
        "0 0 13 * 5",
        utc(2026, 1, 1, 0, 0, 0),
        [
            utc(2026, 1, 2, 0, 0, 0),  // Friday
            utc(2026, 1, 9, 0, 0, 0),  // Friday
            utc(2026, 1, 13, 0, 0, 0), // 13th, Tuesday
        ],
    );
}

#[test]
fn start_exactly_on_fire_time_returns_next_occurrence() {
    assert_next_three(
        "start exactly on fire time",
        "0 9 * * *",
        utc(2026, 4, 18, 9, 0, 0),
        [
            utc(2026, 4, 19, 9, 0, 0),
            utc(2026, 4, 20, 9, 0, 0),
            utc(2026, 4, 21, 9, 0, 0),
        ],
    );
}

#[test]
fn runtime_cron_is_evaluated_in_utc() {
    // The runtime's cron driver takes and returns `DateTime<Utc>` and passes
    // the UTC clock to croner, so cron fields are interpreted in UTC rather
    // than the process-local zone. A local zone would need DST gap/overlap
    // cases; UTC has no daylight-saving transitions.
    assert_next_three(
        "UTC interpretation across a DST-transition date",
        "0 2 * * *",
        utc(2026, 3, 28, 0, 0, 0),
        [
            utc(2026, 3, 28, 2, 0, 0),
            utc(2026, 3, 29, 2, 0, 0),
            utc(2026, 3, 30, 2, 0, 0),
        ],
    );
    assert_next_three(
        "late-evening UTC start",
        "0 9 * * *",
        utc(2026, 4, 18, 23, 30, 0),
        [
            utc(2026, 4, 19, 9, 0, 0),
            utc(2026, 4, 20, 9, 0, 0),
            utc(2026, 4, 21, 9, 0, 0),
        ],
    );
}

#[test]
fn special_characters_accepted_by_croner_3() {
    // All five are accepted on croner 3 and pinned with their next three times.
    let from = utc(2026, 1, 1, 0, 0, 0);

    assert_next_three(
        "L in day-of-month",
        "0 0 L * *",
        from,
        [
            utc(2026, 1, 31, 0, 0, 0),
            utc(2026, 2, 28, 0, 0, 0),
            utc(2026, 3, 31, 0, 0, 0),
        ],
    );
    assert_next_three(
        "W closest weekday",
        "0 0 15W * *",
        from,
        [
            utc(2026, 1, 15, 0, 0, 0),
            utc(2026, 2, 16, 0, 0, 0),
            utc(2026, 3, 16, 0, 0, 0),
        ],
    );
    assert_next_three(
        "# nth weekday",
        "0 0 * * 5#2",
        from,
        [
            utc(2026, 1, 9, 0, 0, 0),
            utc(2026, 2, 13, 0, 0, 0),
            utc(2026, 3, 13, 0, 0, 0),
        ],
    );
    assert_next_three(
        "? in day fields",
        "0 0 ? * *",
        from,
        [
            utc(2026, 1, 2, 0, 0, 0),
            utc(2026, 1, 3, 0, 0, 0),
            utc(2026, 1, 4, 0, 0, 0),
        ],
    );
    assert_next_three(
        "@daily nickname",
        "@daily",
        from,
        [
            utc(2026, 1, 2, 0, 0, 0),
            utc(2026, 1, 3, 0, 0, 0),
            utc(2026, 1, 4, 0, 0, 0),
        ],
    );
}

#[test]
fn invalid_cron_expressions_are_rejected_by_check_and_runtime() {
    let from = utc(2026, 1, 1, 0, 0, 0);

    for (label, expr) in [
        ("4 fields", "0 9 * *"),
        ("6 fields", "0 0 9 * * *"),
        ("7 fields", "0 0 9 * * * *"),
        ("empty expression", ""),
        ("blank expression", "   "),
        ("minute out of range", "60 9 * * *"),
        ("hour out of range", "0 25 * * *"),
        ("day out of range", "0 0 32 * *"),
        ("month out of range", "0 0 * 13 *"),
        ("weekday out of range", "0 0 * * 8"),
        ("nonsense", "not a cron"),
        // Accepted by croner 3; not standard cron. Write `5-59/5` instead.
        ("step on a single minute", "5/5 * * * *"),
        ("step on a single hour", "0 9/2 * * *"),
    ] {
        assert_rejected(label, expr, from);
    }
}
