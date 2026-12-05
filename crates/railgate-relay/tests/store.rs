use std::path::PathBuf;

use railgate_relay::store::StoreHandle;

fn scratch_dir() -> PathBuf {
    // Cargo points integration tests at target/tmp, which is on the big disk
    // (never /tmp on this machine).
    std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap().join("target-tmp"))
}

#[tokio::test]
async fn sqlite_history_persists_and_closes_stale_rows() {
    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("history-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);

    // First process: one cleanly closed tunnel and one left open.
    let store = StoreHandle::open(Some(&path));
    assert!(store.durable(), "a file-backed store is durable");

    let id = store
        .open_tunnel("alpha", Some("1.2.3.4".to_string()), 1000)
        .await;
    assert!(id > 0);
    store.mark_closed(id, 2000, 7, Some("disconnected"));

    let recent = store.recent_closed(10).await;
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].subdomain, "alpha");
    assert_eq!(recent[0].client_ip.as_deref(), Some("1.2.3.4"));
    assert_eq!(recent[0].opened_at, 1000);
    assert_eq!(recent[0].closed_at, Some(2000));
    assert_eq!(recent[0].request_count, 7);
    assert_eq!(recent[0].close_reason.as_deref(), Some("disconnected"));

    // Simulate a crash: the row stays open because the process never closed it.
    let _stale = store.open_tunnel("stale", None, 3000).await;
    store.dispose().await;

    // Restart: opening the db must close rows left open by the old process.
    let store = StoreHandle::open(Some(&path));
    let recent = store.recent_closed(10).await;
    let stale = recent
        .iter()
        .find(|record| record.subdomain == "stale")
        .expect("stale row should be closed on startup");
    assert_eq!(stale.close_reason.as_deref(), Some("relay restart"));
    assert!(recent.iter().any(|record| record.subdomain == "alpha"));
    store.dispose().await;

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
}
