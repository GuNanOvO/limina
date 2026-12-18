use limina_config::{AlignmentStore, ConfigError};
use limina_proto::{
    GeometryFingerprint, OutputAnnounce, PeerId, SeamCalibration, SeamEnd, SeamKey, Side,
};

fn peer(byte: u8) -> PeerId {
    PeerId([byte; 16])
}

fn output(id: u16, x: i32, y: i32, width: u16, height: u16) -> OutputAnnounce {
    OutputAnnounce {
        id,
        x,
        y,
        width,
        height,
        scale_milli: 1000,
        seat: "seat0".to_owned(),
    }
}

fn calibration(a: u8, b: u8) -> SeamCalibration {
    SeamCalibration::new(
        SeamKey::new(
            SeamEnd {
                peer: peer(a),
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: peer(b),
                output: 0,
                side: Side::Left,
            },
        ),
        GeometryFingerprint::new(
            "network",
            &output(0, 0, 0, 1920, 1080),
            &output(0, 1920, 0, 2560, 1440),
        ),
        100.0,
        900.0,
        200.0,
        1200.0,
    )
    .expect("calibration")
}

#[test]
fn missing_alignment_file_loads_empty() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = AlignmentStore::load(dir.path().join("alignment.toml")).expect("load");
    assert!(store.seams().is_empty());
    assert_eq!(store.network_id(), "");
}

#[test]
fn calibrations_round_trip_and_are_sorted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("alignment.toml");
    let mut store = AlignmentStore::load(&path).expect("load");
    store
        .replace("network", vec![calibration(2, 3), calibration(1, 2)])
        .expect("save");
    let loaded = AlignmentStore::load(&path).expect("reload");
    assert_eq!(loaded.network_id(), "network");
    assert_eq!(loaded.seams().len(), 2);
    assert_eq!(loaded.seams()[0].key.first.peer, peer(1));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn switching_network_drops_old_calibrations() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("alignment.toml");
    let mut store = AlignmentStore::load(&path).expect("load");
    store
        .replace("first", vec![calibration(1, 2)])
        .expect("first");
    store.replace("second", Vec::new()).expect("second");
    let loaded = AlignmentStore::load(&path).expect("reload");
    assert_eq!(loaded.network_id(), "second");
    assert!(loaded.seams().is_empty());
}

#[test]
fn wrong_schema_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("alignment.toml");
    std::fs::write(
        &path,
        "schema_version = 1\nnetwork_id = \"network\"\nseams = []\n",
    )
    .expect("write");
    assert!(matches!(
        AlignmentStore::load(&path),
        Err(ConfigError::UnsupportedSchemaVersion { .. })
    ));
}
