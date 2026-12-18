use limina_layout::{
    CalibrationError, GeometryFingerprint, OutputAnnounce, PeerId, SeamCalibration, SeamEnd,
    SeamKey, Side,
};

fn peer(byte: u8) -> PeerId {
    PeerId([byte; 16])
}

fn output(id: u16, x: i32, y: i32, width: u16, height: u16, scale: u16) -> OutputAnnounce {
    OutputAnnounce {
        id,
        x,
        y,
        width,
        height,
        scale_milli: scale,
        seat: "seat0".to_owned(),
    }
}

fn key() -> SeamKey {
    SeamKey::new(
        SeamEnd {
            peer: peer(1),
            output: 0,
            side: Side::Right,
        },
        SeamEnd {
            peer: peer(2),
            output: 1,
            side: Side::Left,
        },
    )
}

fn geometry() -> GeometryFingerprint {
    GeometryFingerprint::new(
        "network",
        &output(0, 0, 0, 1920, 1080, 1000),
        &output(1, 1920, 0, 2560, 1440, 1250),
    )
}

#[test]
fn seam_key_is_order_independent_and_canonical() {
    let a = SeamEnd {
        peer: peer(1),
        output: 0,
        side: Side::Right,
    };
    let b = SeamEnd {
        peer: peer(2),
        output: 1,
        side: Side::Left,
    };
    assert_eq!(SeamKey::new(a, b), SeamKey::new(b, a));
    assert_eq!(SeamKey::new(a, b).first(), a);
    assert_eq!(SeamKey::new(a, b).second(), b);
}

#[test]
fn four_sides_map_both_directions_without_drift() {
    let cases = [
        (Side::Right, Side::Left, 1920, 1080, 2560, 1440),
        (Side::Left, Side::Right, 1440, 2560, 1080, 1920),
        (Side::Bottom, Side::Top, 1920, 1080, 1920, 1440),
        (Side::Top, Side::Bottom, 1920, 1440, 1920, 1080),
    ];
    for (side, opposite, width, height, other_width, other_height) in cases {
        let a = SeamEnd {
            peer: peer(1),
            output: 0,
            side,
        };
        let b = SeamEnd {
            peer: peer(2),
            output: 1,
            side: opposite,
        };
        let calibration = SeamCalibration::new(
            SeamKey::new(a, b),
            GeometryFingerprint::new(
                "network",
                &output(0, 0, 0, width, height, 1000),
                &output(1, 0, 0, other_width, other_height, 1000),
            ),
            100.0,
            900.0,
            200.0,
            1200.0,
        )
        .expect("valid calibration");
        assert_eq!(calibration.map_from(&a, 100.0), Some(200.0));
        assert_eq!(calibration.map_from(&a, 900.0), Some(1200.0));
        assert_eq!(calibration.map_from(&b, 200.0), Some(100.0));
        assert_eq!(calibration.map_from(&b, 1200.0), Some(900.0));
        let mid = calibration.map_from(&a, 500.0).expect("inside range");
        assert!((mid - 700.0).abs() <= 1.0, "{side:?}: {mid}");
        let back = calibration.map_from(&b, mid).expect("inside range");
        assert!((back - 500.0).abs() <= 1.0, "{side:?}: {back}");
        assert_eq!(calibration.map_from(&a, 99.0), None);
        assert_eq!(calibration.map_from(&a, 901.0), None);
    }
}

#[test]
fn every_in_range_point_round_trips_within_one_pixel() {
    let calibration = SeamCalibration::new(key(), geometry(), 120.0, 950.0, 240.0, 1320.0)
        .expect("valid calibration");
    for step in 0..=1000 {
        let u = 120.0 + 830.0 * f64::from(step) / 1000.0;
        let v = calibration
            .map_from(calibration.key().first(), u)
            .expect("in range");
        let back = calibration
            .map_from(calibration.key().second(), v)
            .expect("in range");
        assert!((back - u).abs() <= 1.0, "u={u} v={v} back={back}");
    }
}

#[test]
fn geometry_changes_mark_calibration_stale() {
    let calibration = SeamCalibration::new(key(), geometry(), 100.0, 900.0, 200.0, 1200.0)
        .expect("valid calibration");
    assert!(!calibration.is_stale(&geometry()));
    let changed = GeometryFingerprint::new(
        "network",
        &output(0, 0, 0, 1920, 1080, 1500),
        &output(1, 1920, 0, 2560, 1440, 1250),
    );
    assert!(calibration.is_stale(&changed));
    let other_network = GeometryFingerprint::new(
        "other",
        &output(0, 0, 0, 1920, 1080, 1000),
        &output(1, 1920, 0, 2560, 1440, 1250),
    );
    assert!(calibration.is_stale(&other_network));
}

#[test]
fn invalid_and_degenerate_calibrations_are_rejected() {
    let key = key();
    let geometry = geometry();
    for (u0, u1, v0, v1) in [
        (f64::NAN, 900.0, 200.0, 1200.0),
        (100.0, f64::INFINITY, 200.0, 1200.0),
        (900.0, 100.0, 200.0, 1200.0),
        (100.0, 100.0, 200.0, 1200.0),
        (100.0, 150.0, 200.0, 1200.0),
        (100.0, 900.0, 200.0, 205.0),
        (-1.0, 900.0, 200.0, 1200.0),
        (100.0, 1200.0, 200.0, 1200.0),
    ] {
        assert!(
            SeamCalibration::new(key.clone(), geometry.clone(), u0, u1, v0, v1).is_err(),
            "accepted {u0}..{u1} / {v0}..{v1}"
        );
    }
}

#[test]
fn tiny_extents_and_bad_fingerprints_are_rejected() {
    let key = key();
    let tiny = GeometryFingerprint::new(
        "network",
        &output(0, 0, 0, 1920, 50, 1000),
        &output(1, 0, 0, 1920, 50, 1000),
    );
    assert!(matches!(
        SeamCalibration::new(key, tiny, 0.0, 50.0, 0.0, 50.0),
        Err(CalibrationError::RangeTooSmall)
    ));
}

#[test]
fn ranges_expose_the_protected_and_crossable_intervals() {
    let calibration = SeamCalibration::new(key(), geometry(), 100.0, 900.0, 200.0, 1200.0)
        .expect("valid calibration");
    assert_eq!(calibration.range(calibration.key().first()), (100.0, 900.0));
    assert_eq!(
        calibration.range(calibration.key().second()),
        (200.0, 1200.0)
    );
    assert!(calibration.contains(calibration.key().first(), 100.0));
    assert!(calibration.contains(calibration.key().first(), 900.0));
    assert!(!calibration.contains(calibration.key().first(), 99.99));
    assert!(!calibration.contains(calibration.key().first(), 900.01));
}
