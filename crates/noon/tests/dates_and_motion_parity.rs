use noon::utils::dates::{
    Clock, DAY_MINUTES, add_days, clock_index, date_time_key, diff_days, end_of_month,
    format_days_ko, format_duration_en, format_duration_ko, format_relative_en, format_relative_ko,
    format_short_ko, format_time_ko, format_time_range_ko, from_day, from_minutes, is_iso_date,
    is_iso_time, is_past_due, is_valid_time_zone, minutes_until, span_in_order, start_of_week,
    to_day, to_minutes, weekday,
};
use noon::utils::dissolve::{DissolveEffect, DissolveOptions, MAX_PARTICLES};
use noon::utils::motion::{
    CubicBezier, MotionDuration, TASK_COMPLETE_MS, checkbox_complete_progress,
};

#[test]
fn iso_date_and_time_arithmetic_matches_upstream_dates_ts() {
    assert!(is_iso_date("2026-12-21"));
    assert!(!is_iso_date("2026-02-30"));
    assert!(!is_iso_date("not-a-date"));
    assert!(is_iso_time("09:05"));
    assert!(!is_iso_time("24:00"));

    let day = to_day("2026-12-21").expect("valid date");
    assert_eq!(from_day(day), "2026-12-21");
    assert_eq!(add_days("2026-12-21", 11).unwrap(), "2027-01-01");
    assert_eq!(diff_days("2026-12-25", "2026-12-21").unwrap(), 4);
    assert_eq!(weekday("2026-12-21").unwrap(), 1);
    assert_eq!(start_of_week("2026-12-27").unwrap(), "2026-12-21");
    assert_eq!(end_of_month("2024-02-10").unwrap(), "2024-02-29");

    assert_eq!(to_minutes("15:30").unwrap(), 930);
    assert_eq!(from_minutes(930), "15:30");
    assert_eq!(from_minutes(-10), "00:00");
    assert_eq!(from_minutes(DAY_MINUTES + 100), "23:59");

    let now = Clock {
        date: "2026-12-21".to_string(),
        minutes: 600,
    };
    assert_eq!(
        clock_index("2026-12-21", 600).unwrap() - clock_index("2026-12-20", 600).unwrap(),
        DAY_MINUTES
    );
    assert_eq!(minutes_until("2026-12-21", "11:30", &now).unwrap(), 90);
    assert!(!is_past_due("2026-12-21", None, &now));
    assert!(is_past_due("2026-12-20", None, &now));
    assert!(is_past_due("2026-12-21", Some("10:00"), &now));
    assert!(!is_past_due("2026-12-21", Some("10:01"), &now));
    assert_eq!(date_time_key("2026-12-21", None, true), "2026-12-21T24:00");
    assert_eq!(date_time_key("2026-12-21", None, false), "2026-12-21T00:00");
    assert!(span_in_order(
        Some("2026-12-21"),
        Some("09:00"),
        Some("2026-12-21"),
        Some("10:00")
    ));
    assert!(!span_in_order(
        Some("2026-12-21"),
        Some("11:00"),
        Some("2026-12-21"),
        Some("10:00")
    ));
    assert!(is_valid_time_zone("Asia/Seoul"));
    assert!(!is_valid_time_zone("Mars/Olympus"));
}

#[test]
fn korean_and_english_date_formatters_match_spec() {
    assert_eq!(format_relative_ko("2026-12-21", "2026-12-21"), "오늘");
    assert_eq!(format_relative_ko("2026-12-22", "2026-12-21"), "내일");
    assert_eq!(format_relative_ko("2026-12-23", "2026-12-21"), "모레");
    assert_eq!(format_relative_ko("2026-12-20", "2026-12-21"), "어제");
    assert_eq!(format_relative_ko("2026-12-25", "2026-12-21"), "금요일");
    assert_eq!(
        format_relative_ko("2026-11-20", "2026-12-21"),
        "11월 20일 (금)"
    );
    assert_eq!(
        format_relative_ko("2027-01-03", "2026-12-21"),
        "2027년 1월 3일 (일)"
    );
    assert_eq!(format_short_ko("2026-12-21"), "12/21 (월)");
    assert_eq!(format_days_ko(14), "2주");
    assert_eq!(format_days_ko(5), "5일");
    assert_eq!(format_time_ko("09:05"), "오전 9:05");
    assert_eq!(format_time_ko("15:00"), "오후 3:00");
    assert_eq!(format_time_range_ko("10:00", "11:30"), "오전 10:00 – 11:30");
    assert_eq!(
        format_time_range_ko("11:00", "13:00"),
        "오전 11:00 – 오후 1:00"
    );
    assert_eq!(format_duration_ko(40), "40분");
    assert_eq!(format_duration_ko(60), "1시간");
    assert_eq!(format_duration_ko(135), "2시간 15분");
    assert_eq!(format_duration_ko(4320), "3일");

    assert_eq!(format_relative_en("2026-12-21", "2026-12-21"), "Today");
    assert_eq!(format_relative_en("2026-12-22", "2026-12-21"), "Tomorrow");
    assert_eq!(format_relative_en("2026-12-20", "2026-12-21"), "Yesterday");
    assert_eq!(format_duration_en(90), "1h 30m");
}

#[test]
fn motion_curves_never_overshoot_and_dissolve_caps_particles() {
    assert_eq!(MotionDuration::FAST_MS, 120);
    assert_eq!(MotionDuration::DEFAULT_MS, 180);
    assert_eq!(MotionDuration::MID_MS, 260);
    assert_eq!(MotionDuration::SLOW_MS, 360);
    assert_eq!(TASK_COMPLETE_MS, 600);
    assert_eq!(CubicBezier::EASE_SPRING, CubicBezier::EASE_OUT);

    for curve in [
        CubicBezier::EASE,
        CubicBezier::EASE_OUT,
        CubicBezier::EASE_IN_OUT,
    ] {
        assert!((curve.sample(0.0) - 0.0).abs() < 1e-4);
        assert!((curve.sample(1.0) - 1.0).abs() < 1e-4);
        let mut prev = 0.0f32;
        for step in 1..=20 {
            let t = step as f32 / 20.0;
            let v = curve.sample(t);
            assert!(
                v >= prev - 1e-5 && v <= 1.0 + 1e-5,
                "overshoot or non-monotonic at t={t}: {v}"
            );
            prev = v;
        }
    }

    let (fill_mid, tick_mid) = checkbox_complete_progress(300, false);
    assert!(fill_mid > 0.8 && tick_mid > 0.5);
    let (fill_rm, tick_rm) = checkbox_complete_progress(1, true);
    assert_eq!((fill_rm, tick_rm), (1.0, 1.0));

    let effect = DissolveEffect::from_rect(
        320.0,
        64.0,
        gpui::rgb(0x0d0d0d).into(),
        DissolveOptions::default(),
    );
    assert!(!effect.particles().is_empty());
    assert!(effect.particles().len() <= MAX_PARTICLES);
    assert!(!effect.is_finished(100));
    assert!(effect.is_finished(2000));
}
