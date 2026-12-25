use noon::domain::photo_editor::{
    PHOTO_CROP_RATIO, PHOTO_MAX_ZOOM, PhotoDimensions, PhotoView, clamp_photo_view,
    compute_crop_rect, zoom_photo_at,
};
use noon::domain::pickers::{TimeSlotStep, month_grid_dates, shift_year_month, time_slots};
use noon::domain::signals::{OddsTone, odds_tone};
use noon::domain::timeline_geometry::{
    DEFAULT_SCALE, DaySpan, HOUR_SCALE, MAX_SCALE, MIN_SCALE, TimeInterval, TimelineDragMode,
    TimelineSpan, ZOOM_STOPS, apply_span, bar_time, clamp_scale, clock_span, day_span, days_label,
    has_time, hour_step, layout_intervals, next_by_days, next_by_minutes, snap_minutes, span_label,
    step_scale,
};

#[test]
fn zoom_scale_and_snapping_match_upstream_geometry_ts() {
    assert_eq!(
        ZOOM_STOPS,
        [
            24.0, 36.0, 56.0, 88.0, 140.0, 220.0, 360.0, 576.0, 960.0, 1440.0, 2160.0, 2880.0
        ]
    );
    assert_eq!(MIN_SCALE, 24.0);
    assert_eq!(MAX_SCALE, 2880.0);
    assert_eq!(DEFAULT_SCALE, 36.0);
    assert_eq!(HOUR_SCALE, 300.0);

    assert_eq!(clamp_scale(10.0), 24.0);
    assert_eq!(clamp_scale(5000.0), 2880.0);
    assert_eq!(clamp_scale(140.0), 140.0);

    assert_eq!(step_scale(36.0, 1), 56.0);
    assert_eq!(step_scale(36.0, -1), 24.0);
    assert_eq!(step_scale(24.0, -1), 24.0);
    assert_eq!(step_scale(2880.0, 1), 2880.0);
    assert_eq!(step_scale(100.0, 1), 140.0);
    assert_eq!(step_scale(100.0, -1), 88.0);

    assert_eq!(snap_minutes(360.0), 60);
    assert_eq!(snap_minutes(576.0), 30);
    assert_eq!(snap_minutes(960.0), 15);

    assert_eq!(hour_step(300.0), 6);
    assert_eq!(hour_step(360.0), 3);
    assert_eq!(hour_step(576.0), 2);
    assert_eq!(hour_step(1440.0), 1);
}

#[test]
fn span_clock_and_drag_math_match_upstream_geometry_ts() {
    let untimed = TimelineSpan {
        start_date: Some("2026-12-21".into()),
        due_date: Some("2026-12-23".into()),
        start_time: None,
        due_time: None,
    };
    assert_eq!(
        day_span(&untimed),
        Some(DaySpan {
            start: "2026-12-21".into(),
            end: "2026-12-23".into()
        })
    );
    assert!(!has_time(&untimed));

    let moved = next_by_days(&untimed, TimelineDragMode::Move, 2).expect("moved");
    assert_eq!(moved.start_date.as_deref(), Some("2026-12-23"));
    assert_eq!(moved.due_date.as_deref(), Some("2026-12-25"));

    let clamped_end = next_by_days(&untimed, TimelineDragMode::End, -10).expect("clamped");
    assert_eq!(clamped_end.due_date.as_deref(), Some("2026-12-21"));

    let clamped_start = next_by_days(&untimed, TimelineDragMode::Start, 10).expect("clamped");
    assert_eq!(clamped_start.start_date.as_deref(), Some("2026-12-23"));

    let timed = TimelineSpan {
        start_date: Some("2026-12-21".into()),
        due_date: Some("2026-12-21".into()),
        start_time: Some("09:00".into()),
        due_time: Some("10:30".into()),
    };
    assert!(has_time(&timed));
    let cs = clock_span(&timed).expect("clock span");
    assert_eq!(cs.end_min - cs.start_min, 90);

    let shifted = next_by_minutes(&timed, TimelineDragMode::Move, 90, 15).expect("shifted");
    assert_eq!(shifted.start_time.as_deref(), Some("10:30"));
    assert_eq!(shifted.due_time.as_deref(), Some("12:00"));

    let resized_end = next_by_minutes(&timed, TimelineDragMode::End, -120, 15).expect("resized");
    assert_eq!(resized_end.due_time.as_deref(), Some("09:15"));

    let lone_start = TimelineSpan {
        start_date: Some("2026-12-21".into()),
        due_date: None,
        start_time: Some("14:00".into()),
        due_time: None,
    };
    let lone_cs = clock_span(&lone_start).expect("lone clock span");
    assert_eq!(lone_cs.end_min - lone_cs.start_min, 60);

    let applied = apply_span(
        &timed,
        &TimelineSpan {
            start_date: Some("2026-12-22".into()),
            due_date: Some("2026-12-22".into()),
            start_time: None,
            due_time: Some("15:00".into()),
        },
    );
    assert_eq!(applied.start_time.as_deref(), Some("09:00"));
    assert_eq!(applied.due_time.as_deref(), Some("15:00"));
}

#[test]
fn span_days_and_bar_time_labels_match_upstream() {
    let today = "2026-12-21";
    let same_day_range = TimelineSpan {
        start_date: Some("2026-12-21".into()),
        due_date: Some("2026-12-21".into()),
        start_time: Some("10:00".into()),
        due_time: Some("11:30".into()),
    };
    assert_eq!(
        span_label(&same_day_range, today).as_deref(),
        Some("오늘 오전 10:00 – 11:30")
    );
    assert_eq!(bar_time(&same_day_range).as_deref(), Some("10:00"));

    let running = TimelineSpan {
        start_date: Some("2026-12-20".into()),
        due_date: Some("2026-12-22".into()),
        start_time: None,
        due_time: Some("18:00".into()),
    };
    assert_eq!(
        span_label(&running, today).as_deref(),
        Some("내일 오후 6:00까지")
    );
    assert_eq!(bar_time(&running).as_deref(), Some("~18:00"));

    let future = TimelineSpan {
        start_date: Some("2026-12-24".into()),
        due_date: Some("2026-12-26".into()),
        start_time: None,
        due_time: None,
    };
    assert_eq!(
        span_label(&future, today).as_deref(),
        Some("12/24 (목) – 12/26 (토)")
    );
    assert_eq!(
        days_label(&DaySpan {
            start: "2026-12-24".into(),
            end: "2026-12-26".into()
        }),
        "12/24 – 12/26"
    );
    assert_eq!(
        days_label(&DaySpan {
            start: "2026-12-21".into(),
            end: "2026-12-21".into()
        }),
        "12/21 (월)"
    );
}

#[test]
fn interval_clustering_assigns_minimal_lanes_and_positions() {
    let intervals = vec![
        TimeInterval {
            id: "a".into(),
            start_min: 540,
            end_min: 660,
        },
        TimeInterval {
            id: "b".into(),
            start_min: 600,
            end_min: 720,
        },
        TimeInterval {
            id: "c".into(),
            start_min: 660,
            end_min: 780,
        },
        TimeInterval {
            id: "d".into(),
            start_min: 900,
            end_min: 960,
        },
    ];

    let placed = layout_intervals(&intervals, 480, 1080, 600.0);
    assert_eq!(placed.len(), 4);

    let a = placed.iter().find(|p| p.id == "a").unwrap();
    let b = placed.iter().find(|p| p.id == "b").unwrap();
    let c = placed.iter().find(|p| p.id == "c").unwrap();
    let d = placed.iter().find(|p| p.id == "d").unwrap();

    assert_eq!(a.cluster_id, b.cluster_id);
    assert_eq!(b.cluster_id, c.cluster_id);
    assert_ne!(a.cluster_id, d.cluster_id);

    assert_eq!(a.lane, 0);
    assert_eq!(b.lane, 1);
    assert_eq!(c.lane, 0);
    assert_eq!(a.lane_count, 2);
    assert_eq!(d.lane, 0);
    assert_eq!(d.lane_count, 1);

    assert!((a.start_frac - 0.1).abs() < 1e-4);
    assert!((a.span_frac - 0.2).abs() < 1e-4);
    assert!((a.left_px - 60.0).abs() < 1e-2);
    assert!((a.width_px - 120.0).abs() < 1e-2);
}

#[test]
fn picker_month_grid_time_slots_and_signals_odds_match_spec() {
    let grid = month_grid_dates(2026, 12, 0);
    assert_eq!(grid.len(), 42);
    assert_eq!(grid[0], "2026-11-29");
    assert_eq!(grid[2], "2026-12-01");
    let from_monday = month_grid_dates(2026, 12, 1);
    assert_eq!(from_monday[0], "2026-11-30");
    assert_eq!(month_grid_dates(2026, 11, 1)[0], "2026-10-26");
    assert_eq!(shift_year_month(2026, 12, 1), (2027, 1));
    assert_eq!(shift_year_month(2026, 1, -1), (2025, 12));

    let slots_30 = time_slots(TimeSlotStep::Min30, Some("09:17"), None);
    assert_eq!(slots_30.len(), 49);
    assert!(slots_30.contains(&"09:17".to_string()));

    let slots_15 = time_slots(TimeSlotStep::Min15, None, None);
    assert_eq!(slots_15.len(), 96);

    assert_eq!(odds_tone(Some(0.85)), OddsTone::Ok);
    assert_eq!(odds_tone(Some(0.60)), OddsTone::Warn);
    assert_eq!(odds_tone(Some(0.30)), OddsTone::Danger);
    assert_eq!(odds_tone(None), OddsTone::Muted);
}

#[test]
fn photo_editor_zoom_and_crop_geometry_clamp_inside_image() {
    let dims = PhotoDimensions {
        width: 1200.0,
        height: 800.0,
    };
    let stage = 288.0;
    let clamped = clamp_photo_view(
        PhotoView {
            zoom: 10.0,
            offset_x: 5000.0,
            offset_y: -5000.0,
        },
        dims,
        stage,
    );
    assert_eq!(clamped.zoom, PHOTO_MAX_ZOOM);

    let zoomed = zoom_photo_at(PhotoView::default(), 2.0, (20.0, -10.0), dims, stage);
    assert!((zoomed.zoom - 2.0).abs() < 1e-4);

    let rect = compute_crop_rect(PhotoView::default(), dims, stage);
    assert!((rect.side - 800.0).abs() < 1e-2);
    assert!((rect.x - 200.0).abs() < 1e-2);
    assert!(rect.y.abs() < 1e-2);
    assert!((PHOTO_CROP_RATIO - 240.0 / 288.0).abs() < 1e-5);
}
