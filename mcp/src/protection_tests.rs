//! Publisher-protected books (`book_protection.level` >= 1): no tool returns their text,
//! as in the app's plugin API (`textAvailable: false`).
use crate::db::{Db, ProtectedBookError};
use crate::fixture_tests::{fixture_db, fixture_db_with};
use crate::search::{SearchHit, SearchHitSource};

fn protected(book_id: i64, level: i64) -> Db {
    fixture_db_with(|conn| {
        conn.execute_batch(&format!(
            "CREATE TABLE book_protection (bookId INTEGER PRIMARY KEY NOT NULL, level INTEGER NOT NULL);
             INSERT INTO book_protection VALUES ({book_id}, {level});"
        ))
        .unwrap();
    })
}

fn assert_refused<T: std::fmt::Debug>(result: anyhow::Result<T>, book_id: i64, level: i64) {
    let error = result.unwrap_err();
    let refusal = error
        .downcast_ref::<ProtectedBookError>()
        .unwrap_or_else(|| panic!("not a protection refusal: {error:#}"));
    assert_eq!((refusal.book_id, refusal.level), (book_id, level));
}

#[test]
fn every_level_from_one_up_refuses_the_book_text_and_its_editions() {
    for level in [1, 2, 99] {
        let db = protected(1, level);
        assert_refused(db.get_text(1, 0, 1, true, None), 1, level);
        assert_refused(db.get_text(1, 0, 1, true, Some("Plain")), 1, level);
        assert_refused(db.get_line_anchors(1, 0), 1, level);
        // Other books are not affected.
        assert_eq!(
            db.get_text(2, 0, 10, true, None)
                .unwrap()
                .unwrap()
                .lines
                .len(),
            2
        );
    }
    for level in [-1, 0] {
        let db = protected(1, level);
        assert!(db.get_text(1, 0, 1, true, None).unwrap().is_some());
        assert!(db.get_line_anchors(1, 0).unwrap().is_some());
        assert!(db.get_book_info(1).unwrap().unwrap().protection.is_none());
    }
}

#[test]
fn book_details_and_contents_stay_available_and_report_the_restriction() {
    let db = protected(1, 2);
    let info = serde_json::to_value(db.get_book_info(1).unwrap().unwrap()).unwrap();
    assert_eq!(
        info["protection"],
        serde_json::json!({ "level": 2, "text_available": false })
    );
    assert_eq!(db.get_book_toc(1, 10, None, None).unwrap().entries.len(), 1);
    let free = serde_json::to_value(fixture_db().get_book_info(1).unwrap().unwrap()).unwrap();
    assert!(free.get("protection").is_none());
}

#[test]
fn commentaries_and_link_snippets_of_a_protected_book_are_withheld() {
    let db = protected(2, 1);
    let comments = db.get_commentaries(1, 0, 0, None, 10, 5).unwrap();
    assert_eq!(comments.items.len(), 1, "the link itself is still listed");
    assert_eq!(comments.items[0].text, "");
    assert!(comments.items[0].text_restricted);

    let links = db
        .get_links(1, Some((0, 0)), None, None, "outgoing", 10, 0)
        .unwrap();
    assert_eq!((links[0].book_id, links[0].snippet.as_str()), (2, ""));
    assert!(links[0].text_restricted);

    // The 0.1 fields carry both sides' text; only the protected side is withheld.
    let legacy = &db.legacy_link_fields(&[100]).unwrap()[&100];
    assert_eq!(legacy["target_snippet"], "");
    assert_eq!(legacy["target_text_restricted"], true);
    assert_eq!(legacy["source_snippet"], "בראשית ברא");
    assert!(legacy.get("source_text_restricted").is_none());
}

#[test]
fn unprotected_results_are_unchanged() {
    let db = protected(3, 1);
    let comments = db.get_commentaries(1, 0, 0, None, 10, 5).unwrap();
    assert!(comments.items[0].text.contains("פירוש ראשון"));
    let value = serde_json::to_value(&comments.items[0]).unwrap();
    assert!(value.get("text_restricted").is_none());
}

fn hit(book_id: Option<i64>) -> SearchHit {
    SearchHit {
        source: SearchHitSource::Official,
        book_id,
        line_index: Some(0),
        book_uid: None,
        library: None,
        link: None,
        page: None,
        is_pdf: false,
        title: String::new(),
        reference: String::new(),
        snippet: "טקסט".into(),
        text_restricted: false,
        text_status: "ok",
        continues_to_next_line: false,
        merged_count: 1,
        merged: Vec::new(),
        file_path: String::new(),
    }
}

#[test]
fn search_hits_in_a_protected_book_lose_their_snippet_only() {
    let db = protected(1, 1);
    // A hit of another source (book_id None) is not a seforim.db book.
    let mut hits = [hit(Some(1)), hit(Some(2)), hit(None)];
    db.withhold_protected_hits(&mut hits).unwrap();
    let got: Vec<_> = hits
        .iter()
        .map(|h| (h.snippet.as_str(), h.text_restricted))
        .collect();
    assert_eq!(got, [("", true), ("טקסט", false), ("טקסט", false)]);
}
