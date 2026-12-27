use otzaria_mcp::search::{Mode, Search, SearchRequest};
use rusqlite::Connection;
use std::sync::Mutex;

#[path = "support/index.rs"]
mod index;

#[cfg(unix)]
use otzaria_mcp::db::Db;
#[cfg(unix)]
use otzaria_mcp::paths::Paths;
#[cfg(unix)]
use std::sync::Arc;

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn make_db(path: &std::path::Path, text: &str) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE book (id INTEGER PRIMARY KEY, title TEXT, totalLines INTEGER,
                            categoryId INTEGER, isBaseBook INTEGER);
         CREATE TABLE line (id INTEGER PRIMARY KEY, bookId INTEGER, lineIndex INTEGER, heRef TEXT, content TEXT);
         INSERT INTO book VALUES (1, 'ספר', 1, 1, 0);",
    )
    .unwrap();
    conn.execute_batch(index::CATALOG_TABLES).unwrap();
    conn.execute(
        "INSERT INTO line (id, bookId, lineIndex, content) VALUES (1, 1, 0, ?1)",
        [text],
    )
    .unwrap();
}

fn make_index(index_dir: &std::path::Path) {
    index::build(index_dir, Some("{}"), [(1, 1, "שלום עולם".to_string())]);
}

/// The connection that searches read lines through is closed once they go idle (and at
/// once while the app is updating the database), and the next search reopens it.
#[test]
fn idle_sweep_releases_the_line_source_and_search_reopens_it() {
    let _guard = TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("seforim.db");
    make_db(&db, "שלום עולם");
    let index_dir = tmp.path().join("index");
    make_index(&index_dir);

    let search = Search::open(&index_dir, None, &db, None).unwrap();
    let line_source_open = || search.line_source_state()["open"] == true;
    let request = SearchRequest::new("שלום", Mode::Exact);
    assert!(search.search(&request).unwrap().hits[0]
        .snippet
        .contains("עולם"));
    assert!(line_source_open());

    // used just now: kept
    otzaria_mcp::idle::sweep(std::time::Duration::from_secs(60));
    assert!(line_source_open());
    // the app's update marker: released whatever the idle time
    let marker = otzaria_mcp::idle::update_marker(&db);
    std::fs::write(&marker, b"").unwrap();
    otzaria_mcp::idle::sweep(std::time::Duration::from_secs(60));
    assert!(!line_source_open());
    assert!(search.search(&request).is_err());
    assert!(!line_source_open());
    std::fs::remove_file(&marker).unwrap();

    let again = search.search(&request).unwrap();
    assert_eq!(again.hits[0].text_status, "ok", "{again:?}");
    assert!(line_source_open());
    // idle: released
    otzaria_mcp::idle::sweep(std::time::Duration::ZERO);
    assert!(!line_source_open());
    // nothing ran since: nothing to do
    assert_eq!(otzaria_mcp::idle::sweep(std::time::Duration::ZERO), 0);
}

#[cfg(unix)]
#[test]
fn reopen_after_atomic_database_replacement_reads_new_text() {
    let _guard = TEST_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("seforim.db");
    make_db(&db, "שלום עולם");
    let index_dir = tmp.path().join("index");
    make_index(&index_dir);

    let first = Arc::new(Search::open(&index_dir, None, &db, None).unwrap());
    let request = SearchRequest::new("עולם", Mode::Exact);
    let old = first.search(&request).unwrap();
    assert!(old.hits[0].snippet.contains("עולם"), "{old:?}");

    // Keep searches in flight while the replaced database is opened again.
    let searching = Arc::clone(&first);
    let worker_request = request.clone();
    let worker = std::thread::spawn(move || {
        for _ in 0..20 {
            // the old text, or that the file was replaced
            match searching.search(&worker_request) {
                Ok(old) => assert!(old.hits[0].snippet.contains("עולם"), "{old:?}"),
                Err(e) => assert!(e.to_string().contains("reopen the library"), "{e:#}"),
            }
        }
    });

    let replacement = tmp.path().join("replacement.db");
    make_db(&replacement, "שלום חדש");
    std::fs::rename(&replacement, &db).unwrap();

    let reopened = Search::open(&index_dir, None, &db, None).unwrap();
    let fresh = reopened.search(&request).unwrap();
    assert_eq!(fresh.hits.len(), 1, "{fresh:?}");
    assert!(fresh.hits[0].snippet.contains("חדש"), "{fresh:?}");
    assert_eq!(fresh.hits[0].text_status, "stale", "{fresh:?}");

    let db = Db::open(&Paths {
        db: db.clone(),
        index: Some(index_dir),
        lexical_db: None,
        dictionaries_dir: None,
        snapshot: false,
    })
    .unwrap();
    let text = db.get_text(1, 0, 1, false, None).unwrap().unwrap();
    assert_eq!(text.lines[0].content, "שלום חדש");

    worker.join().unwrap();
}
