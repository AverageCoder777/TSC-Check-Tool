use super::append_asset_replacement_log;
use std::fs;

#[test]
fn consolidates_legacy_folders_without_overwriting_local_files() {
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("local");
    let roaming = temp.path().join("roaming");
    fs::create_dir_all(local.join("route-thumbnails")).unwrap();
    fs::create_dir_all(roaming.join("route-icons")).unwrap();
    fs::write(roaming.join("config.json"), "original").unwrap();
    super::move_legacy_data(&roaming, &local).unwrap();
    assert!(!roaming.exists());
    assert!(local.join("route-icons").is_dir());
    assert!(local.join("route-thumbnails").is_dir());
    fs::create_dir(&roaming).unwrap();
    fs::write(roaming.join("config.json"), "other").unwrap();
    assert!(super::move_legacy_data(&roaming, &local).is_err());
    assert_eq!(
        fs::read_to_string(local.join("config.json")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read_to_string(roaming.join("config.json")).unwrap(),
        "other"
    );
}

#[test]
fn appends_replacement_records_as_json_lines() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("logs").join("replacement_log.jsonl");
    let mut entry = crate::common::domain::AssetReplacementLogEntry {
        timestamp_unix_seconds: 0,
        operation: "Замена отсутствующего ассета".to_owned(),
        route_id: Some("route-id".to_owned()),
        route_name: Some("crate::domain::Route".to_owned()),
        route_path: Some(temp.path().join("route")),
        original_files: vec![
            temp.path()
                .join("route/Scenery/tile.bin")
                .display()
                .to_string(),
        ],
        missing_asset: Some("A/B/Scenery/old.bin".to_owned()),
        replacement_asset: Some("A/B/Scenery/new.bin".to_owned()),
        replaced_files: 1,
        replaced_instances: 2,
        uses: vec![crate::common::domain::AssetReplacementLogUse {
            tile: "тайл X=+000001 Z=-000002".to_owned(),
            source_file: temp
                .path()
                .join("route/Scenery/tile.bin")
                .display()
                .to_string(),
        }],
        backups: vec![temp.path().join("route/Scenery/tile.bin.bak1")],
    };

    append_asset_replacement_log(&path, &mut entry).unwrap();
    append_asset_replacement_log(&path, &mut entry).unwrap();

    let contents = fs::read_to_string(path).unwrap();
    let records: Vec<_> = contents
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["missing_asset"], "A/B/Scenery/old.bin");
    assert_eq!(records[0]["replacement_asset"], "A/B/Scenery/new.bin");
    assert_eq!(records[0]["uses"][0]["tile"], "тайл X=+000001 Z=-000002");
    assert!(
        records[0]["backups"][0]
            .as_str()
            .unwrap()
            .ends_with(".bak1")
    );
    assert!(records[0]["timestamp_unix_seconds"].as_u64().unwrap() > 0);
}
