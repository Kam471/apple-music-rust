//! Vertical slice: a real file goes through scan -> database -> catalog -> engine.
//!
//! This is the local-library counterpart of the Apple path, and it exercises the same
//! engine contract the streaming path uses. If this breaks, playback breaks everywhere.

use std::path::Path;
use std::time::Duration;

use am_audio::{Engine, EngineConfig, Event};
use am_catalog::Catalog;
use am_db::Db;
use am_local::ScanConfig;

fn write_wav(path: &std::path::Path, frames: u32) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 44_100,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).expect("wav");
    for i in 0..frames {
        let value = ((i as f32 * 0.01).sin() * 20_000.0) as i16;
        writer.write_sample(value).expect("left");
        writer.write_sample(-value).expect("right");
    }
    writer.finalize().expect("finalize");
}

#[tokio::test]
async fn import_search_and_play() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("Integration Track.wav");
    write_wav(&file, 44_100);

    let db = Db::open_memory().await.expect("db");
    let report = am_local::scan_folder(&db, dir.path(), &ScanConfig::default())
        .await
        .expect("scan");
    assert_eq!(report.imported, 1, "the file should be imported");

    let rows = db.list_local_tracks().await.expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].sample_rate, 44_100);
    assert_eq!(rows[0].channels, 2);

    let catalog = Catalog::new(db.clone(), None);
    let results = catalog.search("integration", 10).await.expect("search");
    assert_eq!(results.tracks.len(), 1);
    let track = results.tracks.first().expect("track clone").clone();
    assert!(track.qualities[0].is_lossless());

    let (engine, events) = Engine::spawn(EngineConfig::default()).expect("engine");
    engine.load_file(&file, true);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut progressed = false;
    while std::time::Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(200)) {
            Ok(Event::Position { position_ms, .. }) if position_ms > 0 => {
                progressed = true;
                break;
            }
            Ok(Event::Error(_) | Event::TrackFailed(_) | Event::OutputFailed(_)) => break,
            _ => {}
        }
    }
    engine.shutdown();
    assert!(progressed, "playback did not advance");

    let played = db.recent_ids("local", 5).await.expect("history");
    assert!(
        played.is_empty(),
        "history is written by the UI layer, not the engine"
    );
}

/// The names of the songs in the library.
async fn songs(db: &Db) -> Vec<String> {
    let tracks = db.list_local_tracks().await.expect("tracks");
    let mut names: Vec<String> = tracks
        .iter()
        .filter_map(|track| Path::new(&track.path).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_new_scan_forgets_the_files_that_are_gone() {
    let (dir, other) = (
        tempfile::tempdir().expect("tempdir"),
        tempfile::tempdir().expect("tempdir"),
    );
    for name in ["gone.wav", "before.wav", "stays.wav", "small.wav"] {
        write_wav(&dir.path().join(name), 4_410);
    }
    write_wav(&other.path().join("elsewhere.wav"), 4_410);

    let db = Db::open_memory().await.expect("db");
    let scan = |folder: &Path| {
        let (db, folder) = (db.clone(), folder.to_path_buf());
        async move {
            am_local::scan_folder(&db, &folder, &ScanConfig::default())
                .await
                .expect("scan")
        }
    };
    scan(dir.path()).await;
    scan(other.path()).await;
    std::fs::remove_file(other.path().join("elsewhere.wav")).expect("remove");
    std::fs::remove_file(dir.path().join("gone.wav")).expect("remove");
    std::fs::rename(dir.path().join("before.wav"), dir.path().join("after.wav")).expect("rename");
    std::fs::rename(dir.path().join("small.wav"), dir.path().join("SMALL.wav")).expect("rename");

    assert_eq!(scan(dir.path()).await.removed, 3);
    let left = ["SMALL.wav", "after.wav", "elsewhere.wav", "stays.wav"];
    assert_eq!(songs(&db).await, left);

    // Without any music, as a disk that is not there, nothing is forgotten.
    assert_eq!(scan(other.path()).await.removed, 0);
    assert_eq!(songs(&db).await, left);
}

#[tokio::test]
async fn unsupported_files_are_skipped_not_fatal() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("notes.txt"), b"text").expect("write");
    std::fs::write(dir.path().join("broken.flac"), b"not really a flac").expect("write");

    let db = Db::open_memory().await.expect("db");
    let report = am_local::scan_folder(&db, dir.path(), &ScanConfig::default())
        .await
        .expect("scan");
    assert_eq!(report.imported, 0);
}
