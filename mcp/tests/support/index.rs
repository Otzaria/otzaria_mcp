//! Builds a small index of `seforim.db` lines, laid out as the app's index builder does.
#![allow(dead_code)]

use std::path::Path;

use seforim_engine::index::schema::SchemaSpec;
use seforim_engine::{LineDoc, LineIndex};

/// The tables a search reads about the books, beside `book` itself (which needs
/// `categoryId` and `isBaseBook`).
pub const CATALOG_TABLES: &str =
    "CREATE TABLE category(id INTEGER PRIMARY KEY, title TEXT, parentId INTEGER);
     CREATE TABLE author(id INTEGER PRIMARY KEY, name TEXT);
     CREATE TABLE book_author(bookId INTEGER, authorId INTEGER);";

/// `schema_spec.json` of an index the app wrote, without its closing part.
const FIELDS: &str = r#"
  {"name":"line_id","type":"u64","indexed":true,"fast":true,"stored":false,"positions":false},
  {"name":"position","type":"u64","indexed":false,"fast":true,"stored":false,"positions":false},
  {"name":"book_id","type":"u64","indexed":false,"fast":true,"stored":false,"positions":false},
  {"name":"text","type":"text","indexed":true,"fast":false,"stored":false,"positions":true,"tokenizer":"hebrew_marked_parts"},
  {"name":"marked","type":"u64","indexed":true,"fast":false,"stored":false,"positions":false},
  {"name":"line_first","type":"u64","indexed":false,"fast":true,"stored":false,"positions":false},
  {"name":"line_last","type":"u64","indexed":false,"fast":true,"stored":false,"positions":false},
  {"name":"line_flags","type":"u64","indexed":false,"fast":true,"stored":false,"positions":false},
  {"name":"section_id","type":"u64","indexed":false,"fast":true,"stored":false,"positions":false}"#;
const ROLES: &str = r#"{"key":"line_id","sort":"position","group":"book_id","scope":"section_id",
  "flags":"line_flags","text":"text","marked":"marked","first_word":"line_first","last_word":"line_last"}"#;

/// The schema, with more fields when `extra` is not empty (`,{…}`).
pub fn spec(extra: &str) -> SchemaSpec {
    SchemaSpec::from_json(&format!(
        r#"{{"fields":[{FIELDS}{extra}],"roles":{ROLES}}}"#
    ))
    .unwrap()
}

/// Write `<index_dir>/library` with `lines`, each (line id, book id, text), in catalogue
/// order. A build that is not finished has no `payload`.
pub fn build(
    index_dir: &Path,
    payload: Option<&str>,
    lines: impl IntoIterator<Item = (u64, u64, String)>,
) {
    let index = LineIndex::create(&index_dir.join("library"), &spec("")).unwrap();
    let mut writer = index.writer(15_000_000, 1).unwrap();
    let (mut book, mut section) = (0, 0);
    for (position, (line_id, book_id, text)) in lines.into_iter().enumerate() {
        let heading = text.starts_with("<h");
        if book_id != book || heading {
            section = line_id;
        }
        book = book_id;
        writer
            .add(&LineDoc {
                line_id,
                position: position as u64,
                book_id,
                text,
                scope_key: Some(section),
                no_cross: heading,
                extra: Vec::new(),
            })
            .unwrap();
    }
    writer.commit(payload).unwrap();
    writer.close_wait().unwrap();
    index.close_wait();
}
