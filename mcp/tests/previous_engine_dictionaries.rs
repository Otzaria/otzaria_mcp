//! The advanced mode's word lists in an index of the previous engine.

use std::path::Path;

use otzaria_mcp::search::{Mode, Search, SearchRequest, WordOptions};
use rusqlite::Connection;
use search_engine::api::search_engine::{configure_line_source, SearchEngine, TextStorage};

const LINES: [&str; 3] = ["זמן קריאת שמע", "סוד גדול", "מילה אחרת"];

fn build(db: &Path, index: &Path) {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch(
        "CREATE TABLE book(id INTEGER PRIMARY KEY, title TEXT, totalLines INTEGER);
         CREATE TABLE line(id INTEGER PRIMARY KEY, bookId INTEGER, lineIndex INTEGER, heRef TEXT, content TEXT);
         INSERT INTO book VALUES (1, 'ספר', 3);",
    )
    .unwrap();
    for (i, line) in LINES.iter().enumerate() {
        conn.execute(
            "INSERT INTO line(bookId, lineIndex, content) VALUES (1, ?1, ?2)",
            (i, line),
        )
        .unwrap();
    }
    configure_line_source(db.to_string_lossy().into_owned()).unwrap();
    std::fs::create_dir(index).unwrap();
    let mut writer = SearchEngine::new(index.to_str().unwrap());
    writer
        .add_text_book(
            "ספר".into(),
            "/ספר/id:1".into(),
            "id:1".into(),
            LINES.join("\n"),
            None,
            TextStorage::LibraryDb,
            None,
            None,
        )
        .unwrap();
    writer.commit().unwrap();
}

/// The lines that `query` finds with the option that `set` turns on.
fn lines(search: &Search, query: &str, set: fn(&mut WordOptions)) -> Vec<i64> {
    let mut request = SearchRequest::new(query, Mode::Exact);
    set(&mut request.options);
    let found = search.search(&request).unwrap();
    let counted = search.count_by_book(&request).unwrap();
    assert_eq!(counted.values().sum::<u32>(), found.total);
    let mut lines: Vec<i64> = found.hits.iter().filter_map(|hit| hit.line_index).collect();
    lines.sort_unstable();
    lines
}

#[test]
fn the_app_s_files_come_before_the_built_in_lists() {
    let root = tempfile::tempdir().unwrap();
    let (db, index) = (root.path().join("seforim.db"), root.path().join("index"));
    build(&db, &index);

    let search = Search::open(&index, None, &db, None).unwrap();
    assert_eq!(search.info.translation_source, "built-in");
    assert_eq!(search.info.acronyms_source, "built-in");
    assert!(lines(&search, "ק\"ש", |_| {}).is_empty());
    assert_eq!(lines(&search, "ק\"ש", |o| o.acronyms = true), [0]);
    assert!(lines(&search, "רזא", |_| {}).is_empty());
    assert_eq!(lines(&search, "רזא", |o| o.aramaic_translation = true), [1]);
    drop(search);

    let dictionaries = root.path().join("dictionaries");
    std::fs::create_dir(&dictionaries).unwrap();
    let file = |name: &str| dictionaries.join(name);
    std::fs::write(file("dictionary.json"), r#"{"א":[{"רזא":"אחרת"}]}"#).unwrap();
    std::fs::write(file("search_acronyms.json"), r#"{"ק\"ש":["סוד גדול"]}"#).unwrap();
    let search = Search::open(&index, None, &db, Some(&dictionaries)).unwrap();
    assert_eq!(
        Path::new(&search.info.translation_source),
        file("dictionary.json")
    );
    assert_eq!(
        Path::new(&search.info.acronyms_source),
        file("search_acronyms.json")
    );
    assert_eq!(lines(&search, "ק\"ש", |o| o.acronyms = true), [1]);
    assert_eq!(lines(&search, "רזא", |o| o.aramaic_translation = true), [2]);
}
