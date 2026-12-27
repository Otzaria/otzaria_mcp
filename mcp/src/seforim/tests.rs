//! Searches over a small library and an index of it built by the engine itself, laid out
//! as the app's index builder does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;
use seforim_engine::{ExtraValue, LineDoc, LineIndex};

use crate::fixture_tests::fixture_db_with;
use crate::search::{Mode, Search, SearchHit, SearchHitSource, SearchRequest, SearchResponse};

#[path = "../../tests/support/index.rs"]
mod index;
use index::spec;

const USER_FIELDS: &str = r#",
  {"name":"doc_text","type":"text","indexed":false,"fast":false,"stored":true,"positions":false},
  {"name":"path","type":"facet","indexed":true,"fast":false,"stored":false,"positions":false}"#;

const USER_BASE: u64 = 1 << 62;

/// Books 1–3 of [`fixture_db_with`] and four of our own.
const LIBRARY: &str = "
    INSERT INTO category (id, parentId, title, level) VALUES
        (3, NULL, 'הלכה', 0), (4, 3, 'משנה תורה', 1), (5, 4, 'ספר זמנים', 2), (6, 3, 'אחרונים', 1);
    INSERT INTO book (id, categoryId, sourceId, title, orderIndex, totalLines, isBaseBook) VALUES
        (4, 5, 1, 'הלכות שבת', 4, 6, 0), (5, 6, 1, 'ביאור', 5, 2, 0), (6, 6, 1, 'ספר מוגן', 6, 2, 0);
    INSERT INTO author VALUES (1, 'רמב\"ם'), (2, 'פלוני/אלמוני');
    INSERT INTO book_author VALUES (4, 1), (5, 2);
    INSERT INTO generation VALUES (3, 'גאונים');
    INSERT INTO book_generation VALUES (4, 1), (6, 3);
    INSERT INTO line (id, bookId, lineIndex, heRef) VALUES
        (40, 4, 0, 'שבת'), (41, 4, 1, 'שבת א, א'), (42, 4, 2, 'שבת א, ב'), (43, 4, 3, 'שבת א, ג'),
        (44, 4, 4, 'שבת ב'), (45, 4, 5, 'שבת ב, א'),
        (50, 5, 0, 'ביאור א'), (51, 5, 1, 'ביאור ב'),
        (60, 6, 0, 'מוגן א'), (61, 6, 1, 'מוגן ב');
    INSERT INTO line_content VALUES
        (40, '<h2>פרק ראשון</h2>'),
        (41, 'שביתה <b>בשבת</b> ממלאכה מצות עשה שנאמר וביום השביעי תשבות וכל העושה בו'),
        (42, 'מלאכה ביטל מצות עשה ועבר על לא תעשה שנאמר לא תעשה כל מלאכה'),
        (43, 'תּוֹרָה צוה לנו משה'),
        (44, '<h2>פרק שני</h2>'),
        (45, 'השבת וכל המועדות שבתון<br>דחויה היא שבת אצל סכנת נפשות'),
        (50, 'ואמר משה רבינו בשבת זו'),
        (51, 'סוד'),
        (60, 'ענין שבת הנעלם'),
        (61, 'המשך הענין');
    INSERT INTO tocText VALUES (8, 'הלכות  שבת'), (9, 'פרק ראשון'), (10, 'פרק שני'), (11, 'שער א');
    INSERT INTO tocEntry (id, bookId, parentId, textId, level, lineId, isLastChild, hasChildren) VALUES
        (8, 4, NULL, 8, 0, NULL, 0, 1), (9, 4, 8, 9, 1, 40, 0, 0), (10, 4, 8, 10, 1, 44, 1, 0),
        (11, 6, NULL, 11, 0, 60, 1, 0);
    CREATE TABLE line_toc (lineId INTEGER PRIMARY KEY, tocEntryId INTEGER NOT NULL);
    INSERT INTO line_toc VALUES (40, 9), (41, 9), (42, 9), (43, 9), (44, 10), (45, 10), (60, 11), (61, 11);
    CREATE TABLE book_protection (bookId INTEGER PRIMARY KEY NOT NULL, level INTEGER NOT NULL);
    INSERT INTO book_protection VALUES (6, 1);";

/// (key as the app stores it, whether its text is kept, its lines as (text, locator)).
type UserDocument<'a> = (&'a str, bool, &'a [(&'a str, u64)]);

struct Library {
    root: tempfile::TempDir,
}

impl Library {
    fn new() -> Library {
        Library::with(LIBRARY)
    }

    fn with(sql: &str) -> Library {
        let library = Library {
            root: tempfile::tempdir().unwrap(),
        };
        let db = library.db();
        std::fs::create_dir(db.parent().unwrap()).unwrap();
        fixture_db_with(|conn| {
            conn.execute_batch(sql).unwrap();
            conn.execute("VACUUM INTO ?1", [db.to_str().unwrap()])
                .unwrap();
        });
        library.build_index(Some("{}"));
        library
    }

    fn db(&self) -> PathBuf {
        self.root.path().join("books/seforim.db")
    }

    fn index(&self) -> PathBuf {
        self.root.path().join("index")
    }

    /// Index every line of the database, as the app's full build does.
    fn build_index(&self, payload: Option<&str>) {
        let conn = Connection::open(self.db()).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT l.id, l.bookId, c.content FROM line l JOIN line_content c ON c.id = l.id
                 JOIN book b ON b.id = l.bookId ORDER BY b.orderIndex, l.lineIndex",
            )
            .unwrap();
        let lines = stmt
            .query_map([], |row| {
                let text = super::lines::note_layout(row.get(2)?);
                Ok((row.get(0)?, row.get(1)?, text))
            })
            .unwrap();
        index::build(&self.index(), payload, lines.map(Result::unwrap));
    }

    /// Index documents as the app's user index does.
    fn build_user_index(&self, docs: &[UserDocument]) {
        let index = LineIndex::create(&self.index().join("user"), &spec(USER_FIELDS)).unwrap();
        let (text, path) = (
            index.field("doc_text").unwrap(),
            index.field("path").unwrap(),
        );
        let mut writer = index.writer(15_000_000, 1).unwrap();
        let mut registry = serde_json::Map::new();
        for (no, (key, stored, lines)) in docs.iter().enumerate() {
            let first = USER_BASE + ((no as u64) << 22);
            // a section starts at a heading, and at every page of a PDF
            let mut section = first;
            let mut page = None;
            for (i, (line, locator)) in lines.iter().enumerate() {
                let new_page = key.ends_with(".pdf") && page.replace(locator) != Some(locator);
                if new_page || line.starts_with("<h") {
                    section = first + i as u64;
                }
                let mut extra = vec![(path, ExtraValue::Facet(format!("/{key}")))];
                if *stored {
                    extra.push((text, ExtraValue::Text(line.to_string())));
                }
                writer
                    .add(&LineDoc {
                        line_id: first + i as u64,
                        position: first + i as u64,
                        book_id: USER_BASE + no as u64,
                        text: line.to_string(),
                        scope_key: Some(section),
                        no_cross: line.starts_with("<h"),
                        extra,
                    })
                    .unwrap();
            }
            let loc: Vec<(usize, u64)> = lines.iter().map(|l| l.1).enumerate().collect();
            registry.insert(
                key.to_string(),
                serde_json::json!({ "stored": stored, "no": no, "stamp": "s", "lines": lines.len(), "loc": loc }),
            );
        }
        let payload = serde_json::json!({ "docs": registry }).to_string();
        writer.commit(Some(&payload)).unwrap();
        writer.close_wait().unwrap();
        index.close_wait();
    }

    fn open(&self) -> Search {
        self.try_open().unwrap()
    }

    fn try_open(&self) -> anyhow::Result<Search> {
        Search::open(&self.index(), None, &self.db(), None)
    }

    fn open_index(&self) -> super::Index {
        let opened = super::Index::open(&self.index(), None, &self.db(), None);
        opened.unwrap().0
    }

    /// Every file under the index, with its content.
    fn index_files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.index(), &mut out);
        out
    }
}

fn request(query: &str, set: impl FnOnce(&mut SearchRequest)) -> SearchRequest {
    let mut req = SearchRequest::new(query, Mode::Exact);
    set(&mut req);
    req
}

/// (book_id, line_index) of every hit.
fn places(response: &SearchResponse) -> Vec<(i64, i64)> {
    assert_eq!(response.total as usize, response.hits.len(), "one page");
    let place = |hit: &SearchHit| (hit.book_id.unwrap(), hit.line_index.unwrap());
    response.hits.iter().map(place).collect()
}

fn found(search: &Search, query: &str, set: impl FnOnce(&mut SearchRequest)) -> Vec<(i64, i64)> {
    places(&search.search(&request(query, set)).unwrap())
}

#[test]
fn a_hit_has_its_place_reference_and_marked_text() {
    let library = Library::new();
    let search = library.open();
    assert_eq!(search.info.status, "compatible");
    assert_eq!(search.info.documents, 16);
    let out = search.search(&request("בשבת", |_| {})).unwrap();
    assert_eq!((out.mode, out.truncated), ("exact", false));
    assert_eq!(places(&out), [(4, 1), (5, 0)]);
    let hit = &out.hits[0];
    assert_eq!(
        (hit.title.as_str(), hit.reference.as_str(), hit.text_status),
        ("הלכות שבת", "הלכות שבת, פרק ראשון", "ok")
    );
    assert_eq!(hit.file_path, "id:4");
    assert_eq!(hit.link.as_deref(), Some("otzaria://open/book/4?index=1"));
    assert!(
        hit.snippet.starts_with("שביתה «בשבת» ממלאכה"),
        "{}",
        hit.snippet
    );
    assert!(hit.snippet.ends_with("..."), "{}", hit.snippet);

    // Paging counts every hit.
    let page = request("בשבת", |r| (r.offset, r.limit) = (1, 1));
    let page = search.search(&page).unwrap();
    assert_eq!((page.total, page.returned), (2, 1));
    assert_eq!(page.hits[0].book_id, Some(5));
}

#[test]
fn a_phrase_continues_to_the_next_line_but_not_over_a_heading() {
    let library = Library::new();
    let search = library.open();
    let out = search.search(&request("בו מלאכה", |_| {})).unwrap();
    assert_eq!(places(&out), [(4, 1)]);
    let hit = &out.hits[0];
    assert!(hit.continues_to_next_line);
    assert!(
        hit.snippet.contains("העושה «בו» / «מלאכה» ביטל"),
        "{}",
        hit.snippet
    );
    assert!(found(&search, "משה פרק", |_| {}).is_empty());
    // also when a word has any letters around it
    let part = |r: &mut SearchRequest| r.options.partial_word = true;
    assert_eq!(found(&search, "ושה בו מלא", part), [(4, 1)]);
    let prefixes = |r: &mut SearchRequest| r.options.prefixes = true;
    assert_eq!(found(&search, "עושה בו מלאכה", prefixes), [(4, 1)]);
    let suffixes = |r: &mut SearchRequest| r.options.suffixes = true;
    assert_eq!(found(&search, "העושה בו מלאכ", suffixes), [(4, 1)]);
    // words sought anywhere in a line are not completed from the next one
    let paragraph = |r: &mut SearchRequest| r.scope = "same_paragraph".into();
    assert!(found(&search, "בו מלאכה", paragraph).is_empty());
    let two = |r: &mut SearchRequest| r.word_match = "at_least:2".into();
    assert!(found(&search, "בו מלאכה", two).is_empty());
    let mut fuzzy = SearchRequest::new("בו מלאכה", Mode::Fuzzy);
    fuzzy.distance = Some(0);
    assert_eq!(search.search(&fuzzy).unwrap().total, 0);
}

#[test]
fn a_long_passage_is_found_over_the_end_of_a_line() {
    let line = |stem: &str| {
        let words: Vec<String> = ('א'..='ת').map(|c| format!("{stem}{c}")).collect();
        words.join(" ")
    };
    let (first, second) = (line("גד"), line("זח"));
    let library = Library::with(&format!(
        "{LIBRARY} UPDATE line_content SET content = '{first}' WHERE id = 41;
         UPDATE line_content SET content = '{second}' WHERE id = 42;"
    ));
    let passage = format!("{first} {second}");
    assert!(passage.split(' ').count() > super::query::CROSS_LINE_WORDS);
    assert_eq!(found(&library.open(), &passage, |_| {}), [(4, 1)]);
}

#[test]
fn a_short_line_is_shown_with_its_neighbours() {
    let library = Library::new();
    let search = library.open();
    let out = search.search(&request("סוד", |_| {})).unwrap();
    assert_eq!(out.hits[0].snippet, "ואמר משה רבינו בשבת זו «סוד»");
    // a heading: the word before its closing tag
    let out = search.search(&request("שני", |_| {})).unwrap();
    let snippet = &out.hits[0].snippet;
    assert!(snippet.contains("פרק «שני» השבת"), "{snippet}");
}

#[test]
fn options_distance_scope_and_exclusion() {
    let library = Library::new();
    let search = library.open();
    let prefixes = |r: &mut SearchRequest| r.options.grammatical_prefixes = true;
    assert_eq!(found(&search, "שבת", |_| {}), [(4, 5), (6, 0)]);
    assert_eq!(
        found(&search, "שבת", prefixes),
        [(4, 1), (4, 5), (5, 0), (6, 0)]
    );
    // two words between them
    assert!(found(&search, "מצות שנאמר", |_| {}).is_empty());
    assert_eq!(
        found(&search, "מצות שנאמר", |r| r.distance = Some(1)),
        [(4, 1)]
    );
    assert_eq!(
        found(&search, "תעשה מצות", |r| r.scope =
            "same_paragraph".into()),
        [(4, 2)]
    );
    assert_eq!(
        found(&search, "ביטל תשבות", |r| r.scope =
            "same_section".into()),
        [(4, 1), (4, 2)]
    );
    assert_eq!(
        found(&search, "מלאכה", |r| r.negative_query =
            Some("ביטל".into())),
        []
    );
    assert_eq!(
        found(&search, "ביטל סוד", |r| r.word_match = "any".into()),
        [(4, 2), (5, 1)]
    );
    // marks are ignored unless asked for
    assert_eq!(found(&search, "תורה", |_| {}), [(4, 3)]);
    assert_eq!(found(&search, "תּוֹרָה", |r| r.match_nikud = true), [(4, 3)]);
    assert!(found(&search, "תּוֹרֶה", |r| r.match_nikud = true).is_empty());
}

#[test]
fn filters_are_any_within_a_dimension_and_all_across_dimensions() {
    let library = Library::new();
    let search = library.open();
    let hits = |facets: &[&str]| {
        found(&search, "שבת", |r| {
            r.options.grammatical_prefixes = true;
            r.facets = facets.iter().map(|f| f.to_string()).collect();
        })
    };
    let (rambam, biur) = ([(4, 1), (4, 5)], [(5, 0)]);
    assert_eq!(hits(&["/הלכה/משנה תורה"]), rambam);
    assert_eq!(hits(&["/הלכה/אחרונים/id:5"]), biur);
    assert_eq!(hits(&["/author/רמב\"ם"]), rambam);
    assert_eq!(hits(&["/author/פלוני־אלמוני"]), biur);
    assert_eq!(hits(&["/era/ראשונים"]), rambam);
    assert_eq!(hits(&["/base"]), rambam);
    assert_eq!(hits(&["/author/רמב\"ם", "/הלכה/אחרונים"]), []);
    assert_eq!(
        hits(&["/הלכה/אחרונים", "/הלכה/משנה תורה/ספר זמנים"]).len(),
        4
    );
    // whole path segments only
    assert_eq!(hits(&["/הלכה/משנה"]), []);
}

#[test]
fn counts_by_category_dimension_and_book() {
    let library = Library::new();
    let search = library.open();
    let req = request("שבת", |r| r.options.grammatical_prefixes = true);
    let facets = |prefix: &str| -> BTreeMap<String, u64> {
        let counts = search.facet_counts(&req, prefix).unwrap();
        counts.into_iter().map(|c| (c.path, c.count)).collect()
    };
    let map = |rows: &[(&str, u64)]| -> BTreeMap<String, u64> {
        rows.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    };
    assert_eq!(
        facets("/"),
        map(&[("/הלכה", 4), ("/author", 3), ("/era", 3), ("/base", 2)])
    );
    assert_eq!(
        facets("/הלכה"),
        map(&[("/הלכה/משנה תורה", 2), ("/הלכה/אחרונים", 2)])
    );
    assert_eq!(
        facets("/era"),
        map(&[("/era/ראשונים", 2), ("/era/גאונים", 1)])
    );
    let books: BTreeMap<String, u32> = search.count_by_book(&req).unwrap().into_iter().collect();
    assert_eq!(
        books,
        [("id:4", 2), ("id:5", 1), ("id:6", 1)]
            .map(|(k, v)| (k.to_string(), v))
            .into()
    );
}

#[test]
fn a_protected_book_is_found_without_its_text() {
    let library = Library::new();
    let search = library.open();
    let mut out = search.search(&request("הנעלם", |_| {})).unwrap();
    assert_eq!(places(&out), [(6, 0)]);
    assert_eq!(out.hits[0].snippet, "", "no text leaves the backend");
    let db = crate::db::Db::open_file(&library.db(), false).unwrap();
    db.withhold_protected_hits(&mut out.hits).unwrap();
    let hit = &out.hits[0];
    assert!(hit.text_restricted);
    assert_eq!((hit.text_status, hit.title.as_str()), ("ok", "ספר מוגן"));
    assert_eq!(hit.reference, "שער א", "where it is may be told");
}

#[test]
fn a_reference_is_the_path_of_headings_above_the_line() {
    let library = Library::new();
    let search = library.open();
    let reference = |word: &str| {
        let out = search.search(&request(word, |_| {})).unwrap();
        out.hits[0].reference.clone()
    };
    assert_eq!(reference("סכנת"), "הלכות שבת, פרק שני");
    // a heading's own line, which has no `heRef` in the library
    assert_eq!(reference("שני"), "הלכות שבת, פרק שני");
    // a book without headings
    assert_eq!(reference("סוד"), "ביאור");
}

/// `seforim.db` was replaced and the app has not updated the index yet.
#[test]
fn a_line_that_is_now_in_another_book_is_not_shown() {
    let library = Library::new();
    let search = |sql: &str, word: &str| {
        let library = Library::new();
        let conn = Connection::open(library.db()).unwrap();
        conn.execute_batch(sql).unwrap();
        drop(conn);
        let mut out = library.open().search(&request(word, |_| {})).unwrap();
        let db = crate::db::Db::open_file(&library.db(), false).unwrap();
        db.withhold_protected_hits(&mut out.hits).unwrap();
        out
    };
    assert_eq!(found(&library.open(), "סוד", |_| {}), [(5, 1)]);
    // with the very word that was sought, so that only the book tells
    for (moved_to, line) in [(4, 6), (6, 2)] {
        let out = search(
            &format!("UPDATE line SET bookId = {moved_to}, lineIndex = {line} WHERE id = 51"),
            "סוד",
        );
        let hit = &out.hits[0];
        assert_eq!((hit.book_id, hit.title.as_str()), (Some(5), "ביאור"));
        assert_eq!((hit.text_status, hit.snippet.as_str()), ("unavailable", ""));
        assert_eq!((hit.line_index, hit.reference.as_str()), (None, ""));
        assert_eq!((&hit.link, hit.text_restricted), (&None, false));
    }
    // a protected book's line, now numbered in an open one
    let out = search(
        "UPDATE line SET bookId = 5, lineIndex = 2 WHERE id = 60",
        "הנעלם",
    );
    let hit = &out.hits[0];
    assert_eq!((hit.book_id, hit.snippet.as_str()), (Some(6), ""));
    assert!(hit.text_restricted);
    // a phrase over the end of a line, whose next line is now a protected book's
    let out = search(
        "UPDATE line SET bookId = 6, lineIndex = 2 WHERE id = 42",
        "בו מלאכה",
    );
    let hit = &out.hits[0];
    assert_eq!((hit.book_id, hit.text_status), (Some(4), "stale"));
    assert!(!hit.snippet.contains("ביטל"), "{}", hit.snippet);
    // beside another hit, and grouped by heading
    let out = search(
        "UPDATE line SET bookId = 4, lineIndex = 6 WHERE id = 50",
        "בשבת",
    );
    let books: Vec<_> = out
        .hits
        .iter()
        .map(|hit| (hit.book_id, hit.line_index))
        .collect();
    assert_eq!(books, [(Some(4), Some(1)), (Some(5), None)]);
}

#[test]
fn an_index_of_another_seforim_db_says_so() {
    let library = Library::new();
    let file = std::fs::File::options()
        .write(true)
        .open(library.db())
        .unwrap();
    let time = Duration::from_micros(1_798_052_097_089_899);
    file.set_modified(std::time::UNIX_EPOCH + time).unwrap();
    let size = file.metadata().unwrap().len();
    let status = |db: &str| {
        let payload = serde_json::json!({ "lines": 16, "db": db }).to_string();
        library.build_index(Some(&payload));
        library.open().info.status
    };
    let same = format!("{size}|2026-12-23T18:54:57.089899Z");
    assert_eq!(status(&same), "compatible");
    for other in [
        format!("{size}|2026-12-23T18:54:58.089899Z"),
        format!("{}|2026-12-23T18:54:57.089899Z", size + 1),
    ] {
        let status = status(&other);
        assert!(
            status.starts_with("compatible; the app has not matched"),
            "{status}"
        );
    }
}

#[test]
fn a_phrase_is_found_over_the_app_s_footnotes() {
    let library = Library::with(&format!(
        "{LIBRARY} UPDATE line_content SET content = 'אמר<sup class=\"footnote-marker\">1</sup>\
         <i class=\"footnote\">הערת שוליים</i> רבי יוחנן' WHERE id = 51;"
    ));
    let search = library.open();
    let hit = &search.search(&request("אמר רבי", |_| {})).unwrap().hits[0];
    assert_eq!((hit.book_id, hit.text_status), (Some(5), "ok"));
    assert!(hit.snippet.contains("«אמר»"), "{}", hit.snippet);
    assert!(hit.snippet.contains("«רבי» יוחנן"), "{}", hit.snippet);
}

/// From schema 7 the bodies of footnotes are in a table of their own.
#[test]
fn a_footnote_s_body_is_found_and_read_where_it_belongs() {
    let library = Library::with(&format!(
        "{LIBRARY} UPDATE line_content SET content =
             'אמר<sup class=\"footnote-marker\">1</sup> רבי יוחנן' WHERE id = 51;
         CREATE TABLE line_note (lineId INTEGER, noteIndex INTEGER, charPos INTEGER,
                                 hasMarker INTEGER, body TEXT);
         INSERT INTO line_note VALUES (51, 0, 4, 1, 'הערת מילתבדיקה');"
    ));
    let db = crate::db::Db::open_file(&library.db(), false).unwrap();
    let line = |strip| {
        let text = db.get_text(5, 1, 1, strip, None).unwrap().unwrap();
        text.lines[0].content.clone()
    };
    let indexed = super::lines::note_layout(line(false));
    index::build(&library.index(), Some("{}"), [(51, 5, indexed)]);
    let search = library.open();
    let hit = &search.search(&request("מילתבדיקה", |_| {})).unwrap().hits[0];
    assert_eq!((hit.book_id, hit.line_index), (Some(5), Some(1)));
    assert_eq!(hit.text_status, "ok");
    assert!(hit.snippet.contains("הערת «מילתבדיקה»"), "{}", hit.snippet);
    assert!(line(true).contains("הערת מילתבדיקה"), "{}", line(true));
}

#[test]
fn more_words_than_a_search_expands_to_are_reported() {
    let letters = || ('א'..='ת').filter(|c| !"ךםןףץ".contains(*c));
    let mut words = Vec::new();
    for a in letters() {
        for b in letters() {
            words.extend(letters().take(5).map(|c| format!("קק{a}{b}{c}")));
        }
    }
    assert!(words.len() > 2000);
    let library = Library::with(&format!(
        "{LIBRARY} UPDATE line_content SET content = '{}' WHERE id = 51;",
        words.join(" ")
    ));
    let search = library.open();
    let truncated = |word: &str| {
        let part = |r: &mut SearchRequest| r.options.partial_word = true;
        search.search(&request(word, part)).unwrap().truncated
    };
    assert!(truncated("קק"));
    assert!(!truncated("קקאב"));
}

#[test]
fn the_most_costly_searches_are_bounded() {
    let lexicons = super::lexicons::Lexicons::open(None, None);
    let options = |words: usize, set: fn(&mut SearchRequest)| {
        let req = request(&vec!["שבת"; words].join(" "), set);
        super::query::search_options(&req, &lexicons).map(Option::unwrap)
    };
    let (cross, most) = (super::query::CROSS_LINE_WORDS, super::query::MAX_WORDS);
    // a phrase continues to the next line at any length, one with word options up to a limit
    let with_options: [fn(&mut SearchRequest); 2] = [
        |r| r.options.partial_word = true,
        |r| r.options.grammatical_prefixes = true,
    ];
    for set in with_options {
        assert!(options(cross, set).unwrap().cross_line);
        assert!(!options(cross + 1, set).unwrap().cross_line);
    }
    let longest = options(most, |_| {}).unwrap();
    assert!(longest.cross_line);
    assert_eq!(longest.terms.len(), most);
    let e = options(most + 1, |_| {}).unwrap_err().to_string();
    assert!(
        e.contains(&(most + 1).to_string()) && e.contains(&format!("up to {most}")),
        "{e}"
    );
    let fuzzy = |r: &mut SearchRequest| r.mode = Mode::Fuzzy;
    assert!(options(super::query::MAX_FUZZY_WORDS, fuzzy).is_ok());
    assert!(options(super::query::MAX_FUZZY_WORDS + 1, fuzzy).is_err());
    // the excluded words count too
    let e = options(most, |r| r.negative_query = Some("סוד".into()));
    assert!(e.is_err());
}

#[test]
fn a_search_that_takes_too_long_is_stopped() {
    let library = Library::new();
    let index = library.open_index();
    let words = super::query::search_options(&request("שבת", |_| {}), &index.lexicons);
    let words = words.unwrap().unwrap();
    index
        .with_handles(|open| {
            let search = |late: bool, limit| {
                super::within(limit, |cancel| {
                    while late && !cancel.is_cancelled() {
                        std::thread::yield_now();
                    }
                    open.library
                        .search_options_cancellable(&words, Some(cancel))
                })
            };
            assert_eq!(search(false, super::SEARCH_TIME)?.hits.len(), 2);
            let e = search(true, Duration::from_millis(10)).err().unwrap();
            assert!(e.to_string().contains("was stopped after"), "{e:#}");
            Ok(())
        })
        .unwrap();
}

#[test]
fn text_that_changed_since_indexing_is_reported() {
    let library = Library::new();
    let conn = Connection::open(library.db()).unwrap();
    conn.execute_batch(
        "UPDATE line_content SET content = 'טקסט <i>אחר</i>' WHERE id = 51;
         DELETE FROM line WHERE id = 43;",
    )
    .unwrap();
    drop(conn);
    let search = library.open();
    let hit = &search.search(&request("סוד", |_| {})).unwrap().hits[0];
    assert_eq!(
        (hit.text_status, hit.snippet.as_str()),
        ("stale", "טקסט אחר")
    );
    let hit = &search.search(&request("תורה", |_| {})).unwrap().hits[0];
    assert_eq!((hit.text_status, hit.snippet.as_str()), ("unavailable", ""));
    assert_eq!(hit.book_id, Some(4));
}

#[test]
fn results_group_by_heading() {
    let library = Library::new();
    let search = library.open();
    let grouped = |grouping: &str, offset: u32| {
        search.search(&request("שבת מלאכה משה", |r| {
            r.word_match = "any".into();
            r.options.grammatical_prefixes = true;
            r.grouping = grouping.into();
            r.offset = offset;
        }))
    };
    let out = grouped("same_section", 0).unwrap();
    // chapter one (three lines), chapter two, and lines under no heading
    assert_eq!((out.total, out.group_count), (6, Some(4)));
    let first = &out.hits[0];
    assert_eq!((first.line_index, first.merged_count), (Some(1), 3));
    let merged: Vec<_> = first
        .merged
        .iter()
        .map(|m| (m.line_index, m.reference.as_str()))
        .collect();
    let chapter = "הלכות שבת, פרק ראשון";
    assert_eq!(merged, [(Some(2), chapter), (Some(3), chapter)]);
    let rest = grouped("same_section", 1).unwrap();
    assert_eq!((rest.group_count, rest.returned), (Some(4), 3));
    assert_eq!(rest.hits[0].line_index, Some(5));

    let refused = grouped("identical_text", 0).unwrap_err().to_string();
    assert!(refused.contains("identical_text"), "{refused}");
}

/// A group is a section of the index, as in the app: some books have an entry in the table
/// of contents for every line.
#[test]
fn an_entry_for_every_line_does_not_split_a_section() {
    let library = Library::new();
    let conn = Connection::open(library.db()).unwrap();
    conn.execute_batch(
        "INSERT INTO tocEntry (id, bookId, parentId, textId, level, lineId, isLastChild, hasChildren)
             VALUES (12, 4, 9, 11, 2, 41, 0, 0), (13, 4, 9, 11, 2, 42, 0, 0);
         UPDATE line_toc SET tocEntryId = 12 WHERE lineId = 41;
         UPDATE line_toc SET tocEntryId = 13 WHERE lineId = 42;",
    )
    .unwrap();
    drop(conn);
    library.build_user_index(&[
        (
            "uid:7",
            true,
            &[
                ("<h2>פרק א</h2>", 0),
                ("מצות התלויות", 1),
                ("ועוד מצות", 2),
                ("<h2>פרק ב</h2>", 3),
                ("שאר מצות", 4),
            ],
        ),
        (
            "%2FUsers/x/קובץ.pdf",
            true,
            &[("מצות", 0), ("עוד מצות", 0), ("סוף מצות", 1)],
        ),
    ]);
    let search = library.open();
    let out = search.search(&request("מצות", |r| r.grouping = "same_section".into()));
    let out = out.unwrap();
    let cards: Vec<_> = out
        .hits
        .iter()
        .map(|hit| (&hit.source, hit.merged_count))
        .collect();
    use SearchHitSource::{Official, Pdf, User};
    assert_eq!(
        cards,
        [(&Official, 2), (&User, 2), (&User, 1), (&Pdf, 2), (&Pdf, 1)]
    );
    assert_eq!((out.total, out.group_count), (8, Some(5)));
}

#[test]
fn orders_put_foundational_works_and_early_eras_first() {
    let library = Library::new();
    let search = library.open();
    let books = |order: &str| -> Vec<i64> {
        let hits = found(&search, "שבת", |r| {
            r.options.grammatical_prefixes = true;
            r.order = order.into();
        });
        hits.into_iter().map(|(book, _)| book).collect()
    };
    assert_eq!(books("catalogue"), [4, 4, 5, 6]);
    // a foundational work, a book of the Geonim, a book of no era
    assert_eq!(books("generation"), [4, 4, 6, 5]);
    assert_eq!(books("relevance").len(), 4);
}

#[test]
fn personal_books_and_pdfs_are_searched_beside_the_library() {
    let library = Library::new();
    library.build_user_index(&[
        (
            "uid:7",
            true,
            &[
                ("<h1>חידושיי</h1>", 0),
                ("<h2>פרק א</h2>", 1),
                ("<h2>פרק <b>ב</b></h2>", 2),
                ("מאמר על שבת קודש ועוד", 3),
                ("<h2>פרק ג</h2>", 4),
            ],
        ),
        (
            "%2FUsers/x/ספרים/קובץ.pdf",
            true,
            &[("עמוד ראשון", 0), ("שבת בעמוד השלישי", 2)],
        ),
        ("db:extra:3", false, &[("שבת במסד מצורף", 0)]),
    ]);
    let databases = library.root.path().join("databases");
    std::fs::create_dir(&databases).unwrap();
    Connection::open(databases.join("user_books.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE book (id INTEGER, title TEXT); INSERT INTO book VALUES (7, 'חידושיי');",
        )
        .unwrap();

    let search = library.open();
    assert_eq!(search.info.documents, 24);
    let req = request("שבת", |r| r.offset = 2);
    let out = search.search(&req).unwrap();
    assert_eq!((out.total, out.returned), (5, 3));
    let [personal, pdf, attached] = &out.hits[..] else {
        panic!("{out:?}");
    };
    assert_eq!(
        (
            &personal.source,
            personal.title.as_str(),
            personal.line_index
        ),
        (&SearchHitSource::User, "חידושיי", Some(3))
    );
    assert_eq!(personal.reference, "חידושיי, פרק ב");
    assert_eq!(personal.book_uid.as_deref(), Some("uid:7"));
    assert!(
        personal.snippet.contains("על «שבת» קודש"),
        "{}",
        personal.snippet
    );
    assert_eq!(
        (&pdf.source, pdf.title.as_str(), pdf.page),
        (&SearchHitSource::Pdf, "קובץ", Some(3))
    );
    assert_eq!(pdf.reference, "קובץ, עמוד 3");
    assert_eq!(pdf.file_path, "/Users/x/ספרים/קובץ.pdf");
    assert_eq!(pdf.snippet, "עמוד ראשון «שבת» בעמוד השלישי");
    assert_eq!(
        (attached.library.as_deref(), attached.text_status),
        (Some("extra"), "unavailable")
    );

    let user = |facet: &str| {
        let req = request("שבת", |r| r.facets = vec![facet.into()]);
        search.search(&req).unwrap().total
    };
    assert_eq!((user("/ספרים אישיים"), user("/הלכה")), (3, 2));
    let counts = search.facet_counts(&request("שבת", |_| {}), "/").unwrap();
    assert!(counts
        .iter()
        .any(|c| (c.path.as_str(), c.count) == ("/ספרים אישיים", 3)));
}

#[test]
fn a_personal_document_goes_by_the_path_the_app_has() {
    // (the key as the app stores it, the app's own, title)
    let documents = [
        (
            "%2FUsers/x/real%25name.pdf",
            "/Users/x/real%name.pdf",
            "real%name",
        ),
        (
            "%2FUsers/x/ספרים/קובץ אישי.pdf",
            "/Users/x/ספרים/קובץ אישי.pdf",
            "קובץ אישי",
        ),
        (
            "C:%5Cספרים%5Cא 100%2525.pdf",
            r"C:\ספרים\א 100%25.pdf",
            "א 100%25",
        ),
        ("%5C%5Cserver%5Cshare%5Cb.pdf", r"\\server\share\b.pdf", "b"),
    ];
    let library = Library::new();
    library.build_user_index(&documents.map(|(stored, ..)| {
        let lines: &[(&str, u64)] = &[("מילהאישית", 0)];
        (stored, true, lines)
    }));
    let search = library.open();
    let found = |facets: Vec<String>| -> Vec<(String, String)> {
        let req = request("מילהאישית", |r| r.facets = facets);
        let hits = search.search(&req).unwrap().hits.into_iter();
        hits.map(|hit| (hit.file_path, hit.title)).collect()
    };
    let known = documents.map(|(_, key, title)| (key.to_string(), title.to_string()));
    assert_eq!(found(Vec::new()), known);

    // the same path in the counts, and it finds the document again as a filter
    let counts = search.count_by_book(&request("מילהאישית", |_| {})).unwrap();
    assert_eq!(counts.len(), known.len());
    for document in known {
        assert_eq!(counts.get(&document.0), Some(&1), "{document:?}");
        assert_eq!(
            found(vec![format!("/ספרים אישיים/{}", document.0)]),
            [document]
        );
    }
}

#[test]
fn a_document_s_own_path_selects_it_alone_and_a_folder_all_under_it() {
    // (the key as the app stores it, the app's own)
    let documents = [
        ("ext:source/a/%2Fb", "ext:source/a//b"),
        ("ext:source/a/b", "ext:source/a/b"),
        ("ext:source/a/b%2F", "ext:source/a/b/"),
        ("ext:source/a/b/c", "ext:source/a/b/c"),
        ("%2FUsers/x/a.pdf", "/Users/x/a.pdf"),
        ("Users/x/a.pdf", "Users/x/a.pdf"),
        ("%2FUsers/x/a%5Cb.pdf", r"/Users/x/a\b.pdf"),
        ("C:%5Cספרים%5Cא.pdf", r"C:\ספרים\א.pdf"),
        ("C:%5Cספרים%5Cעוד%5Cב.pdf", r"C:\ספרים\עוד\ב.pdf"),
        ("C:%5Cספרים אחרים%5Cג.pdf", r"C:\ספרים אחרים\ג.pdf"),
        ("%5C%5Cserver%5Cshare%5Cb.pdf", r"\\server\share\b.pdf"),
    ];
    let library = Library::new();
    library.build_user_index(&documents.map(|(stored, _)| {
        let lines: &[(&str, u64)] = &[("מילהאישית", 0)];
        (stored, true, lines)
    }));
    let search = library.open();
    let found = |path: &str| -> Vec<String> {
        let facet = format!("/ספרים אישיים/{path}");
        let req = request("מילהאישית", |r| r.facets = vec![facet]);
        let hits = search.search(&req).unwrap().hits.into_iter();
        hits.map(|hit| hit.file_path).collect()
    };
    for (_, key) in documents {
        assert_eq!(found(key), [key]);
    }
    let keys = documents.map(|(_, key)| key);
    for (folder, under) in [
        ("ext:source/a", &keys[..4]),
        ("ext:source/a/", &keys[..4]),
        ("Users/x", &keys[4..7]),
        ("/Users/x/", &keys[4..7]),
        ("/Users/x/a", &keys[..0]),
        ("C:", &keys[7..10]),
        (r"C:\ספרים", &keys[7..9]),
        (r"C:\ספרים\", &keys[7..9]),
        ("C:/ספרים/עוד", &keys[8..9]),
        (r"\\server\share", &keys[10..]),
        ("", &keys[..]),
    ] {
        assert_eq!(found(folder), under, "{folder}");
    }
}

#[test]
fn fuzzy_search_adds_the_dictionary_forms() {
    let library = Library::new();
    let lexical = library.root.path().join("books/lexical.db");
    Connection::open(&lexical)
        .unwrap()
        .execute_batch(
            "CREATE TABLE base (id INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE surface (id INTEGER PRIMARY KEY, value TEXT, base_id INTEGER);
             CREATE TABLE variant (id INTEGER PRIMARY KEY, value TEXT);
             CREATE TABLE surface_variant (surface_id INTEGER, variant_id INTEGER);
             INSERT INTO base VALUES (1, 'שבת');
             INSERT INTO surface VALUES (1, 'שבתון', 1), (2, 'שביתה', 1);",
        )
        .unwrap();
    let query = |search: &Search, word: &str| {
        let mut req = SearchRequest::new(word, Mode::Fuzzy);
        req.distance = Some(0);
        places(&search.search(&req).unwrap())
    };
    let plain = library.open();
    assert_eq!(query(&plain, "שביתה"), [(4, 1)]);
    let search = Search::open(&library.index(), Some(&lexical), &library.db(), None).unwrap();
    assert!(search.info.lexical_dictionary);
    // the noun's lemma and its other form
    assert_eq!(query(&search, "שביתה"), [(4, 1), (4, 5), (6, 0)]);
}

#[test]
fn translations_and_acronyms_widen_the_search() {
    let library = Library::new();
    let dictionaries = library.root.path().join("dictionaries");
    std::fs::create_dir(&dictionaries).unwrap();
    std::fs::write(
        dictionaries.join("dictionary.json"),
        r#"{"dictionary":[{"רזא":"סוד, {ארמית} (רמז)"},{"משה צוה":"רזין"}]}"#,
    )
    .unwrap();
    std::fs::write(
        dictionaries.join("Acronyms.json"),
        r#"{"מ\"ע":["מצות עשה","מאן דאמר עוד"]}"#,
    )
    .unwrap();
    let search = Search::open(&library.index(), None, &library.db(), Some(&dictionaries)).unwrap();
    let file = |name: &str| dictionaries.join(name).to_string_lossy().into_owned();
    assert_eq!(search.info.translation_source, file("dictionary.json"));
    assert_eq!(search.info.acronyms_source, file("Acronyms.json"));
    assert!(found(&search, "רזא", |_| {}).is_empty());
    assert_eq!(
        found(&search, "רזא", |r| r.options.aramaic_translation = true),
        [(5, 1)]
    );
    // a translation of several words is not each of them
    assert!(found(&search, "רזין", |r| r.options.aramaic_translation =
        true)
    .is_empty());
    let acronym = |search: &Search| found(search, "מ\"ע", |r| r.options.acronyms = true);
    assert_eq!(acronym(&search), [(4, 1), (4, 2)]);
    // the app's own list for searches is preferred
    let own = r#"{"מ\"ע":["סכנת נפשות"]}"#;
    std::fs::write(dictionaries.join("search_acronyms.json"), own).unwrap();
    let search = Search::open(&library.index(), None, &library.db(), Some(&dictionaries)).unwrap();
    assert_eq!(acronym(&search), [(4, 5)]);
}

#[test]
fn without_the_app_s_files_the_built_in_lists_widen_the_search() {
    let library = Library::new();
    let dictionaries = library.root.path().join("dictionaries");
    std::fs::create_dir(&dictionaries).unwrap();
    std::fs::write(dictionaries.join("dictionary.json"), "{").unwrap(); // unreadable: passed over
    for dir in [None, Some(dictionaries.as_path())] {
        let search = Search::open(&library.index(), None, &library.db(), dir).unwrap();
        let info = &search.info;
        assert!(info.translation_dictionary && info.acronyms_dictionary);
        assert_eq!(info.translation_source, "built-in");
        assert_eq!(info.acronyms_source, "built-in");
        assert!(found(&search, "רזא", |_| {}).is_empty());
        let translated = found(&search, "רזא", |r| r.options.aramaic_translation = true);
        assert_eq!(translated, [(5, 1)]);
        assert!(found(&search, "ס\"נ", |_| {}).is_empty());
        let acronym = found(&search, "ס\"נ", |r| r.options.acronyms = true);
        assert_eq!(acronym, [(4, 5)]);
    }
}

#[test]
fn the_app_s_files_are_only_read() {
    let library = Library::new();
    library.build_user_index(&[("uid:1", true, &[("שבת", 0)])]);
    // What opening for writing would make again, and clean up.
    for dir in ["library", "user"].map(|name| library.index().join(name)) {
        std::fs::remove_file(dir.join(".seforim-open.lock")).unwrap();
        let temp = dir.join("0123456789abcdef0123456789abcdef.fmi.tmp");
        let temp = std::fs::File::create(temp).unwrap();
        temp.set_modified(std::time::UNIX_EPOCH).unwrap();
    }
    let before = library.index_files();
    let search = library.open();
    assert_eq!(search.search(&request("שבת", |_| {})).unwrap().total, 3);
    drop(search);
    let mut after = library.index_files();
    // Tantivy's own lock on reading `meta.json`: empty, and there after any reader.
    after.retain(|path, _| before.contains_key(path) || !path.ends_with(".tantivy-meta.lock"));
    assert_eq!(before, after);
}

#[test]
fn personal_titles_are_read_without_a_trace() {
    let library = Library::new();
    library.build_user_index(&[("uid:7", true, &[("שבת", 0)])]);
    let title = || {
        library
            .open()
            .search(&request("שבת", |r| r.offset = 2))
            .unwrap()
            .hits[0]
            .title
            .clone()
    };
    let beside = || {
        let files = std::fs::read_dir(library.root.path()).unwrap();
        let mut names: Vec<_> = files
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        names.retain(|name| name.starts_with("user_books"));
        names.sort();
        names
    };
    let path = library.root.path().join("user_books.db");
    let app = Connection::open(&path).unwrap();
    app.execute_batch(
        "PRAGMA journal_mode=WAL; CREATE TABLE book (id INTEGER, title TEXT);
         INSERT INTO book VALUES (7, 'חידושיי');",
    )
    .unwrap();
    // the app has it open, with changes only its log holds
    assert_eq!(title(), "חידושיי");
    drop(app);
    assert_eq!(beside(), ["user_books.db"]);
    assert_eq!(title(), "חידושיי");
    assert_eq!(beside(), ["user_books.db"]);
}

#[test]
fn only_the_word_lists_the_user_named_replace_the_built_in_ones() {
    let library = Library::new();
    let dictionaries = library.root.path().join("dictionaries");
    std::fs::create_dir(&dictionaries).unwrap();
    let left = dictionaries.join("Acronyms.json");
    std::fs::write(&left, r#"{"ס\"נ":["מצות עשה"]}"#).unwrap();
    let source = |args: crate::paths::PathArgs| {
        let paths = crate::paths::PathArgs {
            db: Some(library.db()),
            index: Some(library.index()),
            ..args
        };
        let paths = paths.resolve().unwrap();
        let search = crate::reload::open_search(&paths).unwrap().unwrap();
        search.info.acronyms_source.clone()
    };
    // files an older app left beside the library
    assert_eq!(source(Default::default()), "built-in");
    let named = crate::paths::PathArgs {
        dictionaries_dir: Some(dictionaries.clone()),
        ..Default::default()
    };
    assert_eq!(source(named), left.to_string_lossy());
}

#[test]
fn an_index_is_closed_after_a_few_idle_seconds() {
    let library = Library::new();
    let index = library.open_index();
    let search = || index.search(&request("סוד", |_| {})).unwrap().total_count;
    assert_eq!(search(), 1);
    index.slot.lock().last_used -= super::IDLE;
    let start = std::time::Instant::now();
    while index.slot.lock().open.is_some() {
        assert!(start.elapsed() < Duration::from_secs(20), "still open");
        std::thread::sleep(crate::idle::TICK);
    }
    assert_eq!(search(), 1);
}

#[test]
fn an_idle_index_is_closed_so_the_app_can_replace_it() {
    let library = Library::new();
    let index = library.open_index();
    let search = |word: &str| index.search(&request(word, |_| {}));
    assert_eq!(search("סוד").unwrap().total_count, 1);
    // Another layout needs every handle closed.
    let replace = || {
        let mut spec = spec("");
        spec.fields[1].stored = true;
        LineIndex::create(&library.index().join("library"), &spec).map(LineIndex::close_wait)
    };
    let in_use = index.slot.lock();
    assert!(!index.slot.release(Duration::ZERO), "a search is running");
    assert!(replace().is_err());
    drop(in_use);
    index.slot.release(Duration::ZERO);
    replace().unwrap();
    let e = search("סוד").err().unwrap().to_string();
    assert!(e.contains("still building"), "{e}");
    // The app's build ends: the same server finds the new index.
    library.build_index(Some("{}"));
    assert_eq!(search("סוד").unwrap().total_count, 1);
}

#[test]
fn an_update_of_the_library_pauses_searches_and_frees_the_index() {
    let library = Library::new();
    let index = library.open_index();
    let search = || index.search(&request("סוד", |_| {}));
    assert_eq!(search().unwrap().total_count, 1);
    let long = Duration::from_secs(600);
    assert!(!index.slot.release(long), "in use a moment ago");
    let marker = crate::idle::update_marker(&library.db());
    std::fs::write(&marker, b"").unwrap();
    let e = search().err().unwrap().to_string();
    assert!(e.contains("is updating"), "{e}");
    index.slot.release(long);
    assert!(index.slot.lock().open.is_none());
    std::fs::remove_file(&marker).unwrap();
    assert_eq!(search().unwrap().total_count, 1);
}

#[test]
fn a_removed_index_is_reported_as_missing() {
    let library = Library::new();
    let index = library.open_index();
    index.slot.release(Duration::ZERO);
    std::fs::remove_dir_all(library.index().join("library")).unwrap();
    let e = index.search(&request("סוד", |_| {})).err().unwrap();
    assert!(e.to_string().contains("no search index"), "{e:#}");
}

#[test]
fn unusable_indexes_say_why() {
    let error = |library: &Library| format!("{:#}", library.try_open().err().unwrap());
    let library = Library::new();
    library.build_index(None);
    assert!(error(&library).contains("still building"));
    std::fs::remove_file(library.index().join("library/schema_spec.json")).unwrap();
    let e = error(&library);
    assert!(
        e.contains("Update otzaria-mcp") && e.contains("index format"),
        "{e}"
    );
}

#[cfg(unix)]
#[test]
fn a_read_only_copy_without_its_lock_file_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let library = Library::new();
    let dir = library.index().join("library");
    std::fs::remove_file(dir.join(".tantivy-meta.lock")).unwrap();
    let mode = |mode| std::fs::set_permissions(&dir, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o555);
    let e = format!("{:#}", library.try_open().err().unwrap());
    mode(0o755);
    assert!(e.contains(".tantivy-meta.lock is missing"), "{e}");
    assert!(!e.contains("Update otzaria-mcp"), "{e}");
}

#[test]
fn an_index_of_an_older_app_is_reported_and_left_as_it_is() {
    let library = Library::new();
    for name in ["meta.json", "otzaria_index_meta.json"] {
        std::fs::write(library.index().join(name), b"{}").unwrap();
    }
    // beside the current app's it makes no difference
    assert_eq!(library.open().info.documents, 16);
    std::fs::remove_dir_all(library.index().join("library")).unwrap();
    let before = library.index_files();
    let e = format!("{:#}", library.try_open().err().unwrap());
    assert!(
        e.contains("older Otzaria application") && e.contains("Update the Otzaria application"),
        "{e}"
    );
    assert_eq!(library.index_files(), before);
}

#[test]
fn a_rebuilt_index_is_a_new_version_of_the_library() {
    let library = Library::new();
    let paths = crate::paths::Paths {
        db: library.db(),
        index: Some(library.index()),
        lexical_db: None,
        dictionaries_dir: None,
        snapshot: false,
    };
    let before = crate::reload::fingerprint(&paths);
    assert_eq!(before, crate::reload::fingerprint(&paths));
    library.build_index(Some("{}"));
    let rebuilt = crate::reload::fingerprint(&paths);
    assert_ne!(before, rebuilt);
    library.build_user_index(&[("uid:1", true, &[("שבת", 0)])]);
    assert_ne!(rebuilt, crate::reload::fingerprint(&paths));
}
